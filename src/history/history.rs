#![allow(clippy::module_inception)]
use crate::cli::SortOrder;
use crate::history::{db_extensions, schema};
use crate::network::Network;
use crate::path_update_helpers;
use crate::settings::{HistoryFormat, ResultFilter, ResultSort, Settings, TimeRange};
use crate::shell_history;
use crate::simplified_command::SimplifiedCommand;
use crate::time::to_datetime;
use itertools::Itertools;
use regex::Regex;
use rusqlite::named_params;
use rusqlite::types::ToSql;
use rusqlite::{Connection, MappedRows, Row};
use serde::{Serialize, Serializer};
use std::cmp::Ordering;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::{fmt, fs, io};

#[derive(Debug, Clone, Default)]
pub struct Features {
    pub age_factor: f64,
    pub length_factor: f64,
    pub exit_factor: f64,
    pub recent_failure_factor: f64,
    pub selected_dir_factor: f64,
    pub dir_factor: f64,
    pub overlap_factor: f64,
    pub immediate_overlap_factor: f64,
    pub selected_occurrences_factor: f64,
    pub occurrences_factor: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Command {
    pub id: i64,
    pub cmd: String,
    pub cmd_tpl: String,
    pub session_id: String,
    pub rank: f64,
    pub when_run: Option<i64>,
    pub last_run: Option<i64>,
    pub exit_code: Option<i32>,
    pub selected: bool,
    pub dir: Option<String>,
    pub features: Features,
    pub match_indices: Vec<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DumpCommand {
    pub cmd: String,
    #[serde(serialize_with = "ser_to_datetime")]
    pub when_run: i64,
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.cmd.fmt(f)
    }
}

impl From<Command> for String {
    fn from(command: Command) -> Self {
        command.cmd
    }
}

#[inline]
fn ser_to_datetime<S>(when_run: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&to_datetime(*when_run))
}

#[derive(Debug)]
pub struct History {
    pub connection: Connection,
    pub network: Network,
}

const IGNORED_COMMANDS: [&str; 7] = [
    "pwd",
    "ls",
    "cd",
    "cd ..",
    "clear",
    "history",
    "mcfly search",
];

/// Returns true if `command` should never be recorded, either because of a built-in rule or because
/// it matches the user's `MCFLY_IGNORE_PATTERN` pattern.
fn is_ignored_command(command: &str, commands_to_ignore: Option<&Regex>) -> bool {
    // Ignore empty commands.
    if command.is_empty() {
        return true;
    }

    // Ignore commands added via a ctrl-r search.
    if command.starts_with("#mcfly:") {
        return true;
    }

    // Ignore commands with a leading space.
    if command.starts_with(' ') {
        return true;
    }

    // Ignore built-in blacklisted commands.
    if IGNORED_COMMANDS.contains(&command) {
        return true;
    }

    // Ignore commands matching the user-supplied pattern.
    if let Some(pattern) = commands_to_ignore
        && pattern.is_match(command)
    {
        return true;
    }

    false
}

impl History {
    #[must_use]
    pub fn load(history_format: HistoryFormat) -> History {
        let db_path = Settings::mcfly_db_path();
        let history = if db_path.exists() {
            History::from_db_path(db_path)
        } else {
            History::from_shell_history(history_format)
        };
        schema::migrate(&history.connection);
        history
    }

    pub fn should_add(&self, command: &str, commands_to_ignore: Option<&Regex>) -> bool {
        if is_ignored_command(command, commands_to_ignore) {
            return false;
        }

        // Ignore the previous command (independent of Session ID) so that opening a new terminal
        // window won't replay the last command in the history.
        let last_command = self.last_command(&None);
        if last_command.is_none() {
            return true;
        }
        !command.eq(&last_command.unwrap().cmd)
    }

    pub fn add(
        &self,
        command: &str,
        session_id: &str,
        dir: &str,
        when_run: &Option<i64>,
        exit_code: Option<i32>,
        old_dir: &Option<String>,
    ) {
        self.possibly_update_paths(command, exit_code);
        let selected = self.determine_if_selected_from_ui(command, session_id, dir);
        let simplified_command = SimplifiedCommand::new(command, true);
        self.connection.execute("INSERT INTO commands (cmd, cmd_tpl, session_id, when_run, exit_code, selected, dir, old_dir) VALUES (:cmd, :cmd_tpl, :session_id, :when_run, :exit_code, :selected, :dir, :old_dir)",
                                named_params!{
                                    ":cmd": &command.to_owned(),
                                    ":cmd_tpl": &simplified_command.result,
                                    ":session_id": &session_id.to_owned(),
                                    ":when_run": &when_run.to_owned(),
                                    ":exit_code": &exit_code.clone(),
                                    ":selected": &selected,
                                    ":dir": &dir.to_owned(),
                                    ":old_dir": &old_dir.to_owned(),
                                }).unwrap_or_else(|err| panic!("McFly error: Insert into commands to work ({err})"));
    }

    fn determine_if_selected_from_ui(&self, command: &str, session_id: &str, dir: &str) -> bool {
        let rows_affected = self
            .connection
            .execute(
                "DELETE FROM selected_commands \
                 WHERE cmd = :cmd \
                 AND session_id = :session_id \
                 AND dir = :dir",
                &[
                    (":cmd", &command.to_owned()),
                    (":session_id", &session_id.to_owned()),
                    (":dir", &dir.to_owned()),
                ],
            )
            .unwrap_or_else(|err| {
                panic!("McFly error: DELETE from selected_commands to work ({err})")
            });

        // Delete any other pending selected commands for this session -- they must have been aborted or edited.
        self.connection
            .execute(
                "DELETE FROM selected_commands WHERE session_id = :session_id",
                &[(":session_id", &session_id.to_owned())],
            )
            .unwrap_or_else(|err| {
                panic!("McFly error: DELETE from selected_commands to work ({err})")
            });

        rows_affected > 0
    }

    pub fn record_selected_from_ui(&self, command: &str, session_id: &str, dir: &str) {
        self.connection.execute("INSERT INTO selected_commands (cmd, session_id, dir) VALUES (:cmd, :session_id, :dir)",
                                      &[
                                          (":cmd", &command.to_owned()),
                                          (":session_id", &session_id.to_owned()),
                                          (":dir", &dir.to_owned())
                                      ]).unwrap_or_else(|err| panic!("McFly error: Insert into selected_commands to work ({err})"));
    }

    // Update historical paths in our database if a directory has been renamed or moved.
    pub fn possibly_update_paths(&self, command: &str, exit_code: Option<i32>) {
        let successful = exit_code.is_none() || exit_code.unwrap() == 0;
        let is_move =
            |c: &str| c.to_lowercase().starts_with("mv ") && !c.contains('*') && !c.contains('?');
        if successful && is_move(command) {
            let parts = path_update_helpers::parse_mv_command(command);
            if parts.len() == 2 {
                let normalized_from = path_update_helpers::normalize_path(&parts[0]);
                let normalized_to = path_update_helpers::normalize_path(&parts[1]);

                // If $to/$(base_name($from)) exists, and is a directory, assume we've moved $from into $to.
                // If not, assume we've renamed $from to $to.

                if let Some(basename) = PathBuf::from(&normalized_from).file_name() {
                    if let Some(utf8_basename) = basename.to_str() {
                        if utf8_basename.contains('.') {
                            // It was probably a file.
                            return;
                        }
                        let maybe_moved_directory =
                            PathBuf::from(&normalized_to).join(utf8_basename);
                        if maybe_moved_directory.exists() {
                            if maybe_moved_directory.is_dir() {
                                self.update_paths(
                                    &normalized_from,
                                    maybe_moved_directory.to_str().unwrap(),
                                    false,
                                );
                            } else {
                                // The source must have been a file, so ignore it.
                            }
                            return;
                        }
                    } else {
                        // Don't try to handle non-utf8 filenames, at least for now.
                        return;
                    }
                }

                let to_pathbuf = PathBuf::from(&normalized_to);
                if to_pathbuf.exists() && to_pathbuf.is_dir() {
                    self.update_paths(&normalized_from, &normalized_to, false);
                }
            }
        }
    }

    pub fn find_matches(
        &self,
        cmd: &str,
        num: i16,
        fuzzy: i16,
        result_sort: &ResultSort,
    ) -> Vec<Command> {
        let case_sensitive = Self::is_case_sensitive(cmd);
        let (match_function, like_query) = Self::build_match_query(cmd, fuzzy, case_sensitive);

        let order_by_column: &str = match &result_sort {
            ResultSort::LastRun => "last_run",
            _ => "rank",
        };

        let query: &str = &format!(
            "{} {} {} {} {} {} {}",
            "SELECT id, cmd, cmd_tpl, session_id, when_run, exit_code, selected, dir, rank,
                age_factor, length_factor, exit_factor, recent_failure_factor,
                selected_dir_factor, dir_factor, overlap_factor, immediate_overlap_factor,
                selected_occurrences_factor, occurrences_factor, last_run
            FROM contextual_commands
            WHERE cmd",
            match_function,
            "(:like)",
            if case_sensitive { "" } else { "ESCAPE '\\'" },
            "ORDER BY",
            order_by_column,
            "DESC LIMIT :limit"
        )[..];

        let mut statement = self
            .connection
            .prepare(query)
            .unwrap_or_else(|err| panic!("McFly error: Prepare to work ({err})"));
        let command_iter = statement
            .query_map(
                named_params! { ":like": &like_query, ":limit": &num },
                |row| {
                    let text: String = row
                        .get(1)
                        .unwrap_or_else(|err| panic!("McFly error: cmd to be readable ({err})"));

                    let bounds = Self::calc_match_indices(&text, cmd, fuzzy);

                    Ok(Command {
                        id: row.get(0).unwrap_or_else(|err| {
                            panic!("McFly error: id to be readable ({err})")
                        }),
                        cmd: text,
                        cmd_tpl: row.get(2).unwrap_or_else(|err| {
                            panic!("McFly error: cmd_tpl to be readable ({err})")
                        }),
                        session_id: row.get(3).unwrap_or_else(|err| {
                            panic!("McFly error: session_id to be readable ({err})")
                        }),
                        when_run: row.get(4).unwrap_or_else(|err| {
                            panic!("McFly error: when_run to be readable ({err})")
                        }),
                        exit_code: row.get(5).unwrap_or_else(|err| {
                            panic!("McFly error: exit_code to be readable ({err})")
                        }),
                        selected: row.get(6).unwrap_or_else(|err| {
                            panic!("McFly error: selected to be readable ({err})")
                        }),
                        dir: row.get(7).unwrap_or_else(|err| {
                            panic!("McFly error: dir to be readable ({err})")
                        }),
                        rank: row.get(8).unwrap_or_else(|err| {
                            panic!("McFly error: rank to be readable ({err})")
                        }),
                        match_indices: bounds,
                        features: Features {
                            age_factor: row.get(9).unwrap_or_else(|err| {
                                panic!("McFly error: age_factor to be readable ({err})")
                            }),
                            length_factor: row.get(10).unwrap_or_else(|err| {
                                panic!("McFly error: length_factor to be readable ({err})")
                            }),
                            exit_factor: row.get(11).unwrap_or_else(|err| {
                                panic!("McFly error: exit_factor to be readable ({err})")
                            }),
                            recent_failure_factor: row.get(12).unwrap_or_else(|err| {
                                panic!(
                                    "McFly error: recent_failure_factor to be readable ({err})"
                                )
                            }),
                            selected_dir_factor: row.get(13).unwrap_or_else(|err| {
                                panic!("McFly error: selected_dir_factor to be readable ({err})")
                            }),
                            dir_factor: row.get(14).unwrap_or_else(|err| {
                                panic!("McFly error: dir_factor to be readable ({err})")
                            }),
                            overlap_factor: row.get(15).unwrap_or_else(|err| {
                                panic!("McFly error: overlap_factor to be readable ({err})")
                            }),
                            immediate_overlap_factor: row.get(16).unwrap_or_else(|err| {
                                panic!(
                                    "McFly error: immediate_overlap_factor to be readable ({err})"
                                )
                            }),
                            selected_occurrences_factor: row.get(17).unwrap_or_else(|err| {
                                panic!(
                                    "McFly error: selected_occurrences_factor to be readable ({err})"
                                )
                            }),
                            occurrences_factor: row.get(18).unwrap_or_else(|err| {
                                panic!("McFly error: occurrences_factor to be readable ({err})")
                            }),
                        },
                        last_run: row.get(19).unwrap_or_else(|err| {
                            panic!("McFly error: last_run to be readable ({err})")
                        }),
                    })
                },
            )
            .unwrap_or_else(|err| panic!("McFly error: Query Map to work ({err})"));

        let mut names = Vec::new();
        for result in command_iter {
            names.push(result.unwrap_or_else(|err| {
                panic!("McFly error: Unable to load command from DB ({err})")
            }));
        }

        if fuzzy > 0 && result_sort != &ResultSort::LastRun {
            names = names
                .into_iter()
                .sorted_unstable_by(|a, b| {
                    // Fuzzy matches impose new ordering criteria on top of the
                    // natural rank-based sorting: at the most basic level,
                    // shorter and earlier matches are more likely to be
                    // desired than longer or later matches -- even if they are
                    // ranked a little lower.
                    //
                    // Each match is weighted by the inverse of its length plus
                    // start position, relative to the total length + start of
                    // both matches added together. This yields two complements
                    // which always add up to 1 (e.g. 0.6 vs 0.4). If both
                    // matches have the same length and start position, or if
                    // those balance out exactly, the resulting weights will
                    // both equal 0.5.
                    //
                    // The weights are multiplied by the configurable fuzzy
                    // factor before being added to each result's original
                    // rank. Factors > 1 are a "thumb on the scale" increasing
                    // the likelihood of the weight flipping the outcome for
                    // the originally lower-ranked result.

                    let a_start = *a.match_indices.first().unwrap_or(&0);
                    let b_start = *b.match_indices.first().unwrap_or(&0);

                    let a_len = a.match_indices.last().map(|i| i + 1).unwrap_or(0) - a_start;
                    let b_len = b.match_indices.last().map(|i| i + 1).unwrap_or(0) - b_start;

                    let a_mod =
                        1.0 - (a_start + a_len) as f64 / (a_start + b_start + a_len + b_len) as f64;
                    let b_mod =
                        1.0 - (b_start + b_len) as f64 / (a_start + b_start + a_len + b_len) as f64;

                    PartialOrd::partial_cmp(
                        &(b.rank + b_mod * f64::from(fuzzy)),
                        &(a.rank + a_mod * f64::from(fuzzy)),
                    )
                    .unwrap_or(Ordering::Equal)
                })
                .collect();
        }

        names
    }

    /// Build the SQL match function and pattern for a search string. Characters that are
    /// pattern metacharacters in SQLite are escaped so they match literally, except `%`,
    /// which stays a wildcard in both modes.
    fn build_match_query(cmd: &str, fuzzy: i16, case_sensitive: bool) -> (&'static str, String) {
        let (wildcard, match_function) = if case_sensitive {
            ("*", "GLOB")
        } else {
            ("%", "LIKE")
        };

        let escape = |c: char| -> String {
            match (case_sensitive, c) {
                (true, '%') => "*".to_string(),
                (true, '*' | '?' | '[') => format!("[{c}]"),
                (false, '_' | '\\') => format!("\\{c}"),
                _ => c.to_string(),
            }
        };

        let mut query = wildcard.to_string();
        for c in cmd.chars() {
            query.push_str(&escape(c));
            if fuzzy > 0 {
                query.push_str(wildcard);
            }
        }
        if fuzzy <= 0 {
            query.push_str(wildcard);
        }

        (match_function, query)
    }

    /// Enable case sensitivity when input string contains uppercase
    fn is_case_sensitive(cmd: &str) -> bool {
        cmd.chars().any(|c| c.is_uppercase())
    }

    /// Calculate the indices of the matches in the text.
    fn calc_match_indices(text: &str, cmd: &str, fuzzy: i16) -> Vec<usize> {
        let (text, cmd) = if Self::is_case_sensitive(cmd) {
            (text.to_string(), cmd.to_string())
        } else {
            (text.to_lowercase(), cmd.to_lowercase())
        };

        match fuzzy {
            0 => text
                .match_indices(&cmd)
                .flat_map(|(index, _)| index..index + cmd.len())
                .collect(),
            _ => {
                let mut search_iter = cmd.chars().peekable();

                text.match_indices(|c| {
                    let next = search_iter.peek();

                    if next.is_some() && next.unwrap() == &c {
                        let _advance = search_iter.next();

                        return true;
                    }

                    false
                })
                .map(|m| m.0)
                .collect()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_cache_table(
        &self,
        dir: &str,
        result_filter: &ResultFilter,
        session_id: &Option<String>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        now: Option<i64>,
        limit: Option<i64>,
    ) {
        let lookback: u16 = 3;

        let mut last_commands = self.last_command_templates(session_id, lookback as i16, 0);
        if last_commands.len() < lookback as usize {
            last_commands = self.last_command_templates(&None, lookback as i16, 0);
            while last_commands.len() < lookback as usize {
                last_commands.push(String::new());
            }
        }

        #[allow(unused_variables)]
        let beginning_of_execution = Instant::now();

        self.connection
            .execute("PRAGMA temp_store = MEMORY;", [])
            .unwrap();

        self.connection
            .execute("DROP TABLE IF EXISTS temp.contextual_commands;", [])
            .unwrap_or_else(|err| panic!("McFly error: Removal of temp table to work ({err})"));

        let (mut when_run_min, when_run_max): (f64, f64) = self
            .connection
            .query_row(
                "SELECT IFNULL(MIN(when_run), 0), IFNULL(MAX(when_run), 0) FROM commands",
                [],
                |row| Ok((row.get_unwrap(0), row.get_unwrap(1))),
            )
            .unwrap_or_else(|err| panic!("McFly error: Query to work ({err})"));

        if (when_run_min - when_run_max).abs() < f64::EPSILON {
            when_run_min -= 60.0 * 60.0;
        }

        let max_occurrences: f64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) AS c FROM commands GROUP BY cmd ORDER BY c DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(1.0);

        let max_selected_occurrences: f64 = self.connection
            .query_row("SELECT COUNT(*) AS c FROM commands WHERE selected = 1 GROUP BY cmd ORDER BY c DESC LIMIT 1", [],
                       |row| row.get(0)).unwrap_or(1.0); // FIXME: 1.0 seems wrong.

        let max_length: f64 = self
            .connection
            .query_row(
                "SELECT IFNULL(MAX(LENGTH(cmd)), 0) FROM commands",
                [],
                |row| row.get(0),
            )
            .unwrap_or(100.0);

        let max_id: i64 = self
            .connection
            .query_row("SELECT IFNULL(MAX(id), 0) FROM commands", [], |row| {
                row.get(0)
            })
            .unwrap_or(0);

        let min_id = if let Some(limit_value) = limit {
            if limit_value > max_id {
                0
            } else {
                (max_id as f64 * (1.0 - (limit_value as f64 / max_id as f64))) as i64
            }
        } else {
            0
        };

        let dir_filter_off = match &result_filter {
            ResultFilter::Global => true,
            ResultFilter::CurrentDirectory => false,
        };

        self.connection.execute(
            "CREATE TEMP TABLE contextual_commands AS SELECT
                  id, cmd, cmd_tpl, session_id, when_run, MAX(when_run) AS last_run, exit_code, selected, dir,

                  /* to be filled in later */
                  0.0 AS rank,

                  /* length of the command string */
                  LENGTH(c.cmd) / :max_length AS length_factor,

                  /* age of the last execution of this command (0.0 is new, 1.0 is old) */
                  MIN((:when_run_max - when_run) / :history_duration) AS age_factor,

                  /* average error state (1: always successful, 0: always errors) */
                  SUM(CASE WHEN exit_code = 0 THEN 1.0 ELSE 0.0 END) / COUNT(*) as exit_factor,

                  /* recent failure (1 if failed recently, 0 if not) */
                  MAX(CASE WHEN exit_code != 0 AND :now - when_run < 120 THEN 1.0 ELSE 0.0 END) AS recent_failure_factor,

                  /* percentage run in this directory (1: always run in this directory, 0: never run in this directory) */
                  SUM(CASE WHEN dir = :directory THEN 1.0 ELSE 0.0 END) / COUNT(*) as dir_factor,

                  /* percentage of time selected in this directory (1: only selected in this dir, 0: only selected elsewhere) */
                  SUM(CASE WHEN dir = :directory AND selected = 1 THEN 1.0 ELSE 0.0 END) / (SUM(CASE WHEN selected = 1 THEN 1.0 ELSE 0.0 END) + 1) as selected_dir_factor,

                  /* average contextual overlap of this command (0: none of the last 3 commands has ever overlapped with this command, 1: all of the last three commands always overlap with this command) */
                  SUM((
                    SELECT COUNT(DISTINCT c2.cmd_tpl) FROM commands c2
                    WHERE c2.id >= c.id - :lookback AND c2.id < c.id AND c2.cmd_tpl IN (:last_commands0, :last_commands1, :last_commands2)
                  ) / :lookback_f64) / COUNT(*) AS overlap_factor,

                  /* average overlap with the last command (0: this command never follows the last command, 1: this command always follows the last command) */
                  SUM((SELECT COUNT(*) FROM commands c2 WHERE c2.id = c.id - 1 AND c2.cmd_tpl = :last_commands0)) / COUNT(*) AS immediate_overlap_factor,

                  /* percentage selected (1: this is the most commonly selected command, 0: this command is never selected) */
                  SUM(CASE WHEN selected = 1 THEN 1.0 ELSE 0.0 END) / :max_selected_occurrences AS selected_occurrences_factor,

                  /* percentage of time this command is run relative to the most common command (1: this is the most common command, 0: this is the least common command) */
                  COUNT(*) / :max_occurrences AS occurrences_factor

                  FROM commands c
                  WHERE id > :min_id AND when_run > :start_time AND when_run < :end_time AND (:dir_filter_off OR dir = :directory COLLATE NOCASE)
                  GROUP BY cmd
                  ORDER BY id DESC;",
            named_params! {
                ":when_run_max": &when_run_max,
                ":history_duration": &(when_run_max - when_run_min),
                ":directory": &dir.to_owned(),
                ":dir_filter_off": &dir_filter_off,
                ":max_occurrences": &max_occurrences,
                ":max_length": &max_length,
                ":max_selected_occurrences": &max_selected_occurrences,
                ":lookback": &lookback,
                ":lookback_f64": &f64::from(lookback),
                ":last_commands0": &last_commands[0].clone(),
                ":last_commands1": &last_commands[1].clone(),
                ":last_commands2": &last_commands[2].clone(),
                ":start_time": &start_time.unwrap_or(0).to_owned(),
                ":end_time": &end_time.unwrap_or(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})")).as_secs() as i64).to_owned(),
                ":now": &now.unwrap_or(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})")).as_secs() as i64).to_owned(),
                ":min_id": &min_id,
            }).unwrap_or_else(|err| panic!("McFly error: Creation of temp table to work ({err})"));

        self.connection
            .execute(
                "UPDATE contextual_commands
                 SET rank = nn_rank(age_factor, length_factor, exit_factor,
                                    recent_failure_factor, selected_dir_factor, dir_factor,
                                    overlap_factor, immediate_overlap_factor,
                                    selected_occurrences_factor, occurrences_factor);",
                [],
            )
            .unwrap_or_else(|err| panic!("McFly error: Ranking of temp table to work ({err})"));

        self.connection
            .execute("CREATE INDEX temp.MyIndex ON contextual_commands(id);", [])
            .unwrap_or_else(|err| {
                panic!("McFly error: Creation of index on temp table to work ({err})")
            });

        // println!("Seconds: {}", (beginning_of_execution.elapsed().as_secs() as f64) + (beginning_of_execution.elapsed().subsec_nanos() as f64 / 1000_000_000.0));
    }

    pub fn commands(
        &self,
        session_id: &Option<String>,
        num: i16,
        offset: u16,
        random: bool,
    ) -> Vec<Command> {
        let order = if random { "RANDOM()" } else { "id" };
        let query = if session_id.is_none() {
            format!(
                "SELECT id, cmd, cmd_tpl, session_id, when_run, exit_code, selected, dir FROM commands ORDER BY {order} DESC LIMIT :limit OFFSET :offset"
            )
        } else {
            format!(
                "SELECT id, cmd, cmd_tpl, session_id, when_run, exit_code, selected, dir FROM commands WHERE session_id = :session_id ORDER BY {order} DESC LIMIT :limit OFFSET :offset"
            )
        };

        let closure: fn(&Row) -> rusqlite::Result<Command> = |row| {
            Ok(Command {
                id: row.get(0)?,
                cmd: row.get(1)?,
                cmd_tpl: row.get(2)?,
                session_id: row.get(3)?,
                when_run: row.get(4)?,
                exit_code: row.get(5)?,
                selected: row.get(6)?,
                dir: row.get(7)?,
                ..Command::default()
            })
        };

        if session_id.is_none() {
            self.run_query(&query, &[(":limit", &num), (":offset", &offset)], closure)
        } else {
            self.run_query(
                &query,
                &[
                    (":session_id", &session_id.to_owned().unwrap()),
                    (":limit", &num),
                    (":offset", &offset),
                ],
                closure,
            )
        }
    }

    pub fn run_query<T, F>(&self, query: &str, params: &[(&str, &dyn ToSql)], f: F) -> Vec<T>
    where
        F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
    {
        let mut statement = self.connection.prepare(query).unwrap();

        let rows: MappedRows<_> = statement
            .query_map(params, f)
            .unwrap_or_else(|err| panic!("McFly error: Query Map to work ({err})"));

        let mut vec: Vec<T> = Vec::new();
        for row in rows.flatten() {
            vec.push(row);
        }

        vec
    }

    pub fn last_command(&self, session_id: &Option<String>) -> Option<Command> {
        self.commands(session_id, 1, 0, false).first().cloned()
    }

    pub fn last_command_templates(
        &self,
        session_id: &Option<String>,
        num: i16,
        offset: u16,
    ) -> Vec<String> {
        self.commands(session_id, num, offset, false)
            .iter()
            .map(|command| command.cmd_tpl.clone())
            .collect()
    }

    pub fn delete_command(&self, command: &str) {
        self.connection
            .execute(
                "DELETE FROM selected_commands WHERE cmd = :command",
                &[(":command", &command)],
            )
            .unwrap_or_else(|err| {
                panic!("McFly error: DELETE from selected_commands to work ({err})")
            });

        self.connection
            .execute(
                "DELETE FROM commands WHERE cmd = :command",
                &[(":command", &command)],
            )
            .unwrap_or_else(|err| panic!("McFly error: DELETE from commands to work ({err})"));
    }

    pub fn update_paths(&self, old_path: &str, new_path: &str, print_output: bool) {
        let normalized_old_path = path_update_helpers::normalize_path(old_path);
        let normalized_new_path = path_update_helpers::normalize_path(new_path);

        if normalized_old_path.len() > 1 && normalized_new_path.len() > 1 {
            // Compare prefixes exactly rather than with LIKE, which treats `_` and `%` in the
            // path as wildcards and ignores ASCII case, so it can match unrelated directories.
            let subdir_prefix = normalized_old_path.to_string() + "/";

            let mut dir_update_statement = self.connection.prepare(
                "UPDATE commands SET dir = :new_dir || SUBSTR(dir, :length) WHERE dir = :exact OR SUBSTR(dir, 1, LENGTH(:subdir_prefix)) = :subdir_prefix"
            ).unwrap();

            let mut old_dir_update_statement = self.connection.prepare(
                "UPDATE commands SET old_dir = :new_dir || SUBSTR(old_dir, :length) WHERE old_dir = :exact OR SUBSTR(old_dir, 1, LENGTH(:subdir_prefix)) = :subdir_prefix"
            ).unwrap();

            let affected = dir_update_statement
                .execute(named_params! {
                       ":subdir_prefix": &subdir_prefix,
                       ":exact": &normalized_old_path,
                       ":new_dir": &normalized_new_path,
                       ":length": &(normalized_old_path.chars().count() as u32 + 1),
                })
                .unwrap_or_else(|err| panic!("McFly error: dir UPDATE to work ({err})"));

            old_dir_update_statement
                .execute(named_params! {
                    ":subdir_prefix": &subdir_prefix,
                    ":exact": &normalized_old_path,
                    ":new_dir": &normalized_new_path,
                    ":length": &(normalized_old_path.chars().count() as u32 + 1),
                })
                .unwrap_or_else(|err| panic!("McFly error: old_dir UPDATE to work ({err})"));

            if print_output {
                println!(
                    "McFly: Command database paths renamed from {normalized_old_path} to {normalized_new_path} (affected {affected} commands)"
                );
            }
        } else if print_output {
            println!("McFly: Not updating paths due to invalid options.");
        }
    }

    pub fn dump(&self, time_range: &TimeRange, order: &SortOrder) -> Vec<DumpCommand> {
        let mut where_clause = String::new();
        // Were there condtions in where clause?
        let mut has_conds = false;
        let mut params: Vec<(&str, &dyn ToSql)> = Vec::with_capacity(2);

        if !time_range.is_full() {
            where_clause.push_str("WHERE");

            if let Some(since) = &time_range.since {
                where_clause.push_str(" :since <= when_run");
                has_conds = true;
                params.push((":since", since));
            }

            if let Some(before) = &time_range.before {
                if has_conds {
                    where_clause.push_str(" AND");
                }

                where_clause.push_str(" when_run < :before");
                params.push((":before", before));
            }
        }

        let query = format!(
            "SELECT cmd, when_run FROM commands {} ORDER BY when_run {}",
            where_clause,
            order.to_str()
        );
        self.run_query(&query, params.as_slice(), |row| {
            Ok(DumpCommand {
                cmd: row.get(0)?,
                when_run: row.get(1)?,
            })
        })
    }

    fn from_shell_history(history_format: HistoryFormat) -> History {
        print!(
            "McFly: Importing shell history for the first time. This may take a minute or two..."
        );
        io::stdout()
            .flush()
            .unwrap_or_else(|err| panic!("McFly error: STDOUT flush should work ({err})"));

        // Load this first to make sure it works before we create the DB.
        let commands =
            shell_history::full_history(&shell_history::history_file_path(), history_format);

        // Use ~/.mcfly if it already exists, or create 'mcfly' folder in XDG_DATA_DIR
        let mcfly_db_path = Settings::mcfly_db_path();
        let mcfly_db_dir = mcfly_db_path.parent().unwrap();

        fs::create_dir_all(mcfly_db_dir)
            .unwrap_or_else(|_| panic!("Unable to create {mcfly_db_dir:?}"));

        // Make ~/.mcfly/history.db
        let mut connection = Connection::open(&mcfly_db_path)
            .unwrap_or_else(|_| panic!("Unable to create history DB at {:?}", mcfly_db_path));

        db_extensions::add_db_functions(&connection);

        connection.execute_batch(
            "CREATE TABLE commands( \
                      id INTEGER PRIMARY KEY AUTOINCREMENT, \
                      cmd TEXT NOT NULL, \
                      cmd_tpl TEXT, \
                      session_id TEXT NOT NULL, \
                      when_run INTEGER NOT NULL, \
                      exit_code INTEGER NOT NULL, \
                      selected INTEGER NOT NULL, \
                      dir TEXT, \
                      old_dir TEXT \
                  ); \
                  CREATE INDEX command_cmds ON commands (cmd);\
                  CREATE INDEX command_session_id ON commands (session_id);\
                  CREATE INDEX command_dirs ON commands (dir);\
                  \
                  CREATE TABLE selected_commands( \
                      id INTEGER PRIMARY KEY AUTOINCREMENT, \
                      cmd TEXT NOT NULL, \
                      session_id TEXT NOT NULL, \
                      dir TEXT NOT NULL \
                  ); \
                  CREATE INDEX selected_command_session_cmds ON selected_commands (session_id, cmd);"
        ).unwrap_or_else(|err| panic!("McFly error: Unable to initialize history db ({err})"));

        let transaction = connection
            .transaction()
            .unwrap_or_else(|err| panic!("McFly error: Unable to begin transaction ({err})"));
        {
            let mut statement = transaction
                .prepare("INSERT INTO commands (cmd, cmd_tpl, session_id, when_run, exit_code, selected) VALUES (:cmd, :cmd_tpl, :session_id, :when_run, :exit_code, :selected)")
                .unwrap_or_else(|err| panic!("McFly error: Unable to prepare insert ({err})"));
            for command in commands {
                if !IGNORED_COMMANDS.contains(&command.command.as_str()) {
                    let simplified_command = SimplifiedCommand::new(&command.command, true);
                    if !command.command.is_empty()
                        && !simplified_command.result.is_empty()
                        && let Err(e) = statement.execute(named_params! {
                            ":cmd": &command.command,
                            ":cmd_tpl": &simplified_command.result.clone(),
                            ":session_id": &"IMPORTED",
                            ":when_run": &command.when,
                            ":exit_code": &0,
                            ":selected": &0,
                        })
                    {
                        println!(
                            "A single history line could not be saved due to '{}' (command was '{}'), but other inserts should be fine.",
                            e, command.command
                        );
                    }
                }
            }
        }
        transaction
            .commit()
            .unwrap_or_else(|err| panic!("McFly error: Unable to commit transaction: ({err})"));

        schema::first_time_setup(&connection);

        println!("done.");

        History {
            connection,
            network: Network::default(),
        }
    }

    fn from_db_path(path: PathBuf) -> History {
        let connection = Connection::open(path)
            .unwrap_or_else(|err| panic!("McFly error: Unable to open history database ({err})"));
        db_extensions::add_db_functions(&connection);
        History {
            connection,
            network: Network::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{History, db_extensions, is_ignored_command};
    use crate::network::Network;
    use crate::settings::{ResultFilter, ResultSort};
    use regex::Regex;
    use rusqlite::Connection;

    fn matches(text: &str, search: &str, fuzzy: i16) -> bool {
        let case_sensitive = History::is_case_sensitive(search);
        let (function, pattern) = History::build_match_query(search, fuzzy, case_sensitive);
        let escape = if case_sensitive { "" } else { "ESCAPE '\\'" };
        Connection::open_in_memory()
            .unwrap()
            .query_row(
                &format!("SELECT ?1 {function} ?2 {escape}"),
                [text, &pattern],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn underscore_matches_literally_in_case_insensitive_search() {
        for fuzzy in [0, 1] {
            assert!(matches("ls _build", "_", fuzzy));
            assert!(!matches("│   │", "_", fuzzy));
            assert!(!matches("abc", "a_c", fuzzy));
            assert!(matches("a_c", "a_c", fuzzy));
        }
    }

    #[test]
    fn backslash_matches_literally_in_case_insensitive_search() {
        assert!(matches(r"echo a\b", r"a\b", 0));
        assert!(!matches("echo ab", r"a\b", 0));
    }

    #[test]
    fn glob_metacharacters_match_literally_in_case_sensitive_search() {
        for fuzzy in [0, 1] {
            assert!(matches("Foo a?b", "Foo a?b", fuzzy));
            assert!(!matches("Foo axb", "Foo a?b", fuzzy));
            assert!(matches("Foo [x]", "Foo [x]", fuzzy));
            assert!(matches("Foo a*b", "Foo a*b", fuzzy));
        }
    }

    #[test]
    fn current_directory_filter_matches_the_path_literally() {
        let connection = Connection::open_in_memory().unwrap();
        db_extensions::add_db_functions(&connection);
        connection
            .execute_batch(
                "CREATE TABLE commands(
                    id INTEGER PRIMARY KEY AUTOINCREMENT, cmd TEXT NOT NULL, cmd_tpl TEXT,
                    session_id TEXT NOT NULL, when_run INTEGER NOT NULL,
                    exit_code INTEGER NOT NULL, selected INTEGER NOT NULL,
                    dir TEXT, old_dir TEXT
                );
                CREATE TABLE selected_commands(
                    id INTEGER PRIMARY KEY AUTOINCREMENT, cmd TEXT NOT NULL,
                    session_id TEXT NOT NULL, dir TEXT NOT NULL
                );",
            )
            .unwrap();
        let history = History {
            connection,
            network: Network::default(),
        };
        for (when, dir) in ["/w/a_b%", "/w/axb%", "/w/a_bcd", "/w/a_b%/sub", "/w/A_B%"]
            .into_iter()
            .enumerate()
        {
            let when = Some(when as i64 + 1);
            history.add(&format!("echo {dir}"), "test", dir, &when, Some(0), &None);
        }

        let filter = ResultFilter::CurrentDirectory;
        history.build_cache_table("/w/a_b%", &filter, &None, None, None, None, None);
        let mut found: Vec<String> = history
            .find_matches("", 10, 0, &ResultSort::LastRun)
            .into_iter()
            .map(|command| command.cmd)
            .collect();
        found.sort();

        // Case is ignored so that the filter still works when a directory on a
        // case-insensitive filesystem is entered with different capitalization.
        assert_eq!(found, ["echo /w/A_B%", "echo /w/a_b%"]);
    }

    #[test]
    fn it_ignores_builtin_and_special_commands() {
        assert!(is_ignored_command("", None));
        assert!(is_ignored_command("#mcfly:git status", None));
        assert!(is_ignored_command(" secret command", None));
        assert!(is_ignored_command("ls", None));
        assert!(!is_ignored_command("git status", None));
    }

    #[test]
    fn it_ignores_commands_matching_the_user_pattern() {
        let pattern = Regex::new("^(foo|bar) ").unwrap();
        assert!(is_ignored_command("foo --baz", Some(&pattern)));
        assert!(is_ignored_command("bar qux", Some(&pattern)));
        assert!(!is_ignored_command("git commit", Some(&pattern)));
    }

    #[test]
    fn the_user_pattern_leaves_unrelated_commands_alone() {
        let pattern = Regex::new("password").unwrap();
        assert!(is_ignored_command(
            "mysql -u root -psuperpassword",
            Some(&pattern)
        ));
        assert!(!is_ignored_command("echo hello", Some(&pattern)));
    }

    #[test]
    fn the_user_pattern_supports_unicode_perl_classes_and_case_folding() {
        let pattern = Regex::new(r"(?i)password|\btoken\b").unwrap();
        assert!(is_ignored_command(
            "export API_PASSWORD=secret",
            Some(&pattern)
        ));
        assert!(is_ignored_command("curl -H 'token: abc'", Some(&pattern)));
        assert!(!is_ignored_command("git status", Some(&pattern)));
    }
}
