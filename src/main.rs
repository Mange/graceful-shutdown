mod matcher;
mod options;
mod processes;
mod signal;
mod styles;

use anstream::{eprintln, println};
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use regex::{RegexSet, RegexSetBuilder};
use snafu::{ErrorCompat, Whatever, prelude::*};
use std::io::BufRead;
use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};
use users::uid_t;

use crate::matcher::Matcher;
use crate::options::{CliOptions, NormalOptions, Options, UserMode};
use crate::processes::{KillError, Process};
use crate::signal::Signal;
use crate::styles::{COMMANDLINE, ERROR, PROCESS_NAME, WARNING};

fn list_signals() {
    // Print user-centric text if stdout is to a terminal. If piping stdout to some other process,
    // this text will not be shown.
    let is_tty = ::std::io::stdout().is_terminal();

    if is_tty {
        println!("Currently supported signals:");
    }

    for signal in Signal::iterator() {
        println!("{}\t{}", signal.number(), signal);
    }

    if is_tty {
        println!("Signal names does not require the SIG prefix, and are case-insensitive.");
    }
}

fn generate_completions(shell: Shell) {
    let mut app = CliOptions::command();
    let name = app.get_name().to_string();

    clap_complete::aot::generate(shell, &mut app, name, &mut io::stdout());
}

fn main() {
    use std::process::exit;
    let options = Options::from(CliOptions::parse());

    match options {
        options::Options::ListSignals => list_signals(),
        options::Options::GenerateCompletions { shell } => generate_completions(shell),
        options::Options::Normal(normal_options) => match run(&normal_options) {
            Ok(true) => exit(0),
            Ok(false) => exit(1),
            Err(err) => {
                if !normal_options.output_mode.is_quiet() {
                    print_error(&err);
                }
                exit(1);
            }
        },
    }
}

fn print_error(err: &Whatever) {
    for (level, cause) in err.iter_chain().enumerate() {
        let prefix = if level == 0 { "Error:" } else { "Caused by:" };
        let indentation = format!("\n{indent:width$}", indent = "", width = level * 2);
        let message = cause.to_string().replace('\n', &indentation);

        eprintln!(
            "{ERROR}{indent:width$}{prefix} {message}{ERROR:#}",
            indent = "",
            width = level * 2,
        );
    }
}

fn run(options: &NormalOptions) -> Result<bool, Whatever> {
    let matcher = Matcher::new(
        load_patterns(options).whatever_context("Could not load patterns")?,
        options.match_mode,
    );

    let processes =
        all_processes(options, &matcher).whatever_context("Could not build process list")?;

    // Time to shut them down
    if options.dry_run {
        Ok(dry_run(options, &processes))
    } else {
        Ok(real_run(options, processes))
    }
}

fn load_patterns(options: &NormalOptions) -> Result<RegexSet, Whatever> {
    if ::std::io::stdin().is_terminal() && !options.output_mode.is_quiet() {
        eprintln!(
            "{WARNING}WARNING: Reading processlist from TTY stdin. Exit with ^D when you are done, or ^C to abort.{WARNING:#}",
        );
    }

    let stdin = io::stdin();
    let patterns: Vec<String> = stdin
        .lock()
        .lines()
        .map_while(Result::ok)
        .map(strip_comment)
        .filter(|s| !s.is_empty())
        .collect();

    RegexSetBuilder::new(&patterns)
        .case_insensitive(true)
        .build()
        .whatever_context("Could not build regexes")
}

fn all_processes(options: &NormalOptions, matcher: &Matcher) -> Result<Vec<Process>, Whatever> {
    let iter = match &options.user_mode {
        UserMode::Everybody => Process::all()?,
        UserMode::OnlyMe => Process::all_from_user(users::get_current_uid())?,
        UserMode::Only(name) => Process::all_from_user(
            find_user_by_name(name)
                .with_whatever_context(|_| format!("Could not find username {name}"))?,
        )?,
    };

    Ok(iter
        .filter_map(Result::ok)
        .filter(|process| matcher.is_match(process))
        .collect::<Vec<_>>())
}

#[derive(Debug, Snafu)]
pub enum UserError {
    #[snafu(display("Could not find user with name \"{name}\""))]
    NotFound { name: String },
}

fn find_user_by_name(name: &str) -> Result<uid_t, UserError> {
    users::get_user_by_name(name)
        .ok_or_else(|| UserError::NotFound {
            name: name.to_owned(),
        })
        .map(|user| user.uid())
}

fn strip_comment(line: String) -> String {
    match line.find('#') {
        Some(index) => line[0..index].trim().to_string(),
        None => line,
    }
}

fn dry_run(options: &NormalOptions, processes: &[Process]) -> bool {
    // If we're not rendering anything, might as well skip the iteration completely.
    if options.output_mode.is_quiet() {
        return true;
    }

    for process in processes {
        println!(
            "Would have sent {signal} to process {process}",
            signal = options.terminate_signal,
            process = human_process_description(options, process),
        );
    }

    true
}

fn real_run(options: &NormalOptions, mut processes: Vec<Process>) -> bool {
    let mut success = true;

    // Try to terminate all the processes. If any process failed to receive the signal, then remove
    // it from the list so the coming waiting part does not wait for any process that will not be
    // terminated anyway.
    //
    // As an example, if a process has a "Permission denied" error, it will fail to get the
    // terminate signal. Why would we be waiting on this process and then try to kill it when that
    // too will fail?
    processes.retain(|process| {
        verbose_signal_message(options.terminate_signal, options, process);
        if send_with_error_handling(options.terminate_signal, options, process) {
            true
        } else {
            success = false;
            false
        }
    });

    // Wait for processess to die
    if let Some(wait_time) = options.wait_time {
        let start = Instant::now();

        while start.elapsed() < wait_time {
            ::std::thread::sleep(Duration::from_millis(100));

            // Remove dead processes
            processes.retain(|process| {
                let is_alive = process.is_alive();

                if options.output_mode.is_verbose() && !is_alive {
                    eprintln!(
                        "Process shut down: {process}",
                        process = human_process_description(options, process),
                    );
                }

                is_alive
            });

            if processes.is_empty() {
                return success;
            }
        }

        // Time is up. Kill remaining processes.
        if options.kill {
            if options.output_mode.is_verbose() {
                eprintln!("{ERROR}Timeout reached. Forcefully shutting down processes.{ERROR:#}",);
            }
            for process in &processes {
                verbose_signal_message(options.kill_signal, options, process);
                if !send_with_error_handling(options.kill_signal, options, process) {
                    success = false;
                }
            }
        } else {
            if !options.output_mode.is_quiet() {
                eprintln!("{WARNING}WARNING: Some processes are still alive.{WARNING:#}",);
            }
            if options.output_mode.is_verbose() {
                for process in &processes {
                    eprintln!(
                        "Process {process}",
                        process = human_process_description(options, process)
                    );
                }
            }
            success = false;
        }
    }

    success
}

fn verbose_signal_message(signal: Signal, options: &NormalOptions, process: &Process) {
    if options.output_mode.is_verbose() {
        eprintln!(
            "Sending {signal} to process {process}",
            signal = signal,
            process = human_process_description(options, process),
        );
    }
}

#[must_use]
fn send_with_error_handling(signal: Signal, options: &NormalOptions, process: &Process) -> bool {
    match process.send(signal) {
        // Trying to stop a process that does not exist is not an error.
        Ok(()) | Err(KillError::DoesNotExist) => true,
        Err(error) => {
            eprintln!(
                "{ERROR}Failed to send {signal} to{ERROR:#} {process}: {ERROR}{error}{ERROR:#}",
                signal = signal,
                process = human_process_description(options, process),
                error = error,
            );
            false
        }
    }
}

fn human_process_description(options: &NormalOptions, process: &Process) -> String {
    use crate::matcher::MatchMode;

    match options.match_mode {
        MatchMode::Basename => format!(
            "{PROCESS_NAME}{pid}{PROCESS_NAME:#} ({PROCESS_NAME}{name}{PROCESS_NAME:#})",
            pid = process.pid(),
            name = process.name(),
        ),
        MatchMode::Commandline => format!(
            "{PROCESS_NAME}{pid}{PROCESS_NAME:#} ({PROCESS_NAME}{name}{PROCESS_NAME:#}): {COMMANDLINE}{cmdline}{COMMANDLINE:#}",
            pid = process.pid(),
            name = process.name(),
            cmdline = process.commandline(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_strips_comments() {
        assert_eq!(
            strip_comment(String::from("Foobar")),
            String::from("Foobar"),
        );

        assert_eq!(strip_comment(String::from("Foo#bar")), String::from("Foo"),);

        assert_eq!(
            strip_comment(String::from(" Complicated # oh yes!! # another one")),
            String::from("Complicated"),
        );

        assert_eq!(
            strip_comment(String::from("# Just a comment")),
            String::new(),
        );

        assert_eq!(
            strip_comment(String::from("  \t# Just a comment")),
            String::new(),
        );
    }
}
