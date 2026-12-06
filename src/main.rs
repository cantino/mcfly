use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mcfly::dumper::Dumper;
use mcfly::fake_typer;
use mcfly::history::History;
use mcfly::init::Init;
use mcfly::interface::Interface;
use mcfly::settings::Mode;
use mcfly::settings::Settings;
use mcfly::shell_history;
use mcfly::stats_generator::StatsGenerator;
use mcfly::trainer::Trainer;

fn handle_addition(settings: &Settings) {
    let history = History::load(settings.history_format);
    if history.should_add(&settings.command, settings.commands_to_ignore.as_ref()) {
        history.add(
            &settings.command,
            &settings.session_id,
            &settings.dir,
            &settings.when_run,
            settings.exit_code,
            &settings.old_dir,
        );

        if let Some(append_to_histfile) = &settings.append_to_histfile {
            let histfile = PathBuf::from(append_to_histfile);
            let command = shell_history::HistoryCommand::new(
                &settings.command,
                settings.when_run.unwrap_or(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_else(|err| panic!("McFly error: Time went backwards ({err})"))
                        .as_secs() as i64,
                ),
                settings.history_format,
            );
            shell_history::append_history_entry(&command, &histfile, settings.debug);
        }
    }
}

fn handle_search(settings: &Settings) {
    let history = History::load(settings.history_format);
    let result = Interface::new(settings, &history).display();
    if let Some(cmd) = result.selection {
        if let Some(path) = &settings.output_selection {
            // Output selection results to a file.
            let mut out: String = String::new();

            // First we say the desired mode, depending on the key pressed by the user - simply
            // displaying the selected command, or running it.
            if result.run {
                out.push_str("mode run\n");
            } else {
                out.push_str("mode display\n");
            }

            // Next, the desired commandline selected by the user. Commands can span several lines,
            // so newlines (and backslashes) are escaped to keep one request per line.
            out.push_str("commandline ");
            out.push_str(&escape_selection(&cmd));
            out.push('\n');

            // Finally, any requests for deletion of commands from shell history, for cases where
            // shells need to handle this natively instead of through us editing HISTFILE/MCFLY_HISTFILE.
            for delete_request in result.delete_requests {
                out.push_str("delete ");
                out.push_str(&escape_selection(&delete_request));
                out.push('\n');
            }

            fs::write(path, &out)
                .unwrap_or_else(|err| panic!("McFly error: unable to write to {path}: {err}"));
        } else if cmd.contains('\n') {
            // Typing the newlines would run the command a line at a time.
            eprintln!(
                "McFly: multi-line commands can't be typed into the terminal; use McFly's default shell integration instead of TIOCSTI."
            );
        } else {
            fake_typer::use_tiocsti(&cmd);

            if result.run {
                fake_typer::use_tiocsti("\n");
            }
        }
    }
}

/// Escapes a command for the selection output file: `\` becomes `\\` and a newline becomes `\n`.
/// The shell integrations undo this.
fn escape_selection(command: &str) -> String {
    command.replace('\\', "\\\\").replace('\n', "\\n")
}

fn handle_train(settings: &Settings) {
    let mut history = History::load(settings.history_format);
    Trainer::new(settings, &mut history).train();
}

fn handle_move(settings: &Settings) {
    let history = History::load(settings.history_format);
    history.update_paths(&settings.old_dir.clone().unwrap(), &settings.dir, true);
}

fn handle_init(settings: &Settings) {
    Init::new(&settings.init_mode);
}

fn handle_dump(settings: &Settings) {
    let history = History::load(settings.history_format);
    Dumper::new(settings, &history).dump();
}

fn handle_stats(settings: &Settings) {
    let history = History::load(settings.history_format);
    let stats = StatsGenerator::new(&history).generate_stats(settings);
    println!("{stats}");
}

fn main() {
    let mut settings = Settings::parse_args();

    settings.load_config();

    match settings.mode {
        Mode::Add => {
            handle_addition(&settings);
        }
        Mode::Search => {
            handle_search(&settings);
        }
        Mode::Train => {
            handle_train(&settings);
        }
        Mode::Move => {
            handle_move(&settings);
        }
        Mode::Init => {
            handle_init(&settings);
        }
        Mode::Dump => {
            handle_dump(&settings);
        }
        Mode::Stats => handle_stats(&settings),
    }
}

#[cfg(test)]
mod tests {
    use super::escape_selection;

    #[test]
    fn escape_selection_works() {
        assert_eq!(escape_selection("ls"), "ls");
        assert_eq!(escape_selection("a\nb"), "a\\nb");
        assert_eq!(escape_selection("a\\nb"), "a\\\\nb");
        assert_eq!(
            escape_selection("cat <<EOF\ndelete me\nEOF"),
            "cat <<EOF\\ndelete me\\nEOF"
        );
    }
}
