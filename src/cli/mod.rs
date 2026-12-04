mod archive;
mod args;
mod authoring;
mod bundling;
mod cache;
mod execution;
mod export;
mod inspection;
mod locking;
mod output;
mod presentation;
#[cfg(any(unix, windows))]
mod progress;
mod runtime_config;

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    io::Write as _,
    path::PathBuf,
    process::ExitCode,
};

use clap::{
    CommandFactory, Parser,
    error::{ContextKind, ContextValue, ErrorKind},
};

use crate::core::{
    canonical::MAX_SAFE_INTEGER,
    planning::CandidateFilters,
    public_schemas::{PUBLIC_SCHEMAS, PublicSchema},
};
use crate::runtime::repository::check_repository;
use args::{CheckArgs, Cli, Command, PlanArgs, SelectionArgs};

use crate::cli::output::{
    CommandError, CommandResult, EXIT_SUCCESS, OutputFormat, render_diagnostic, write_result,
};

const DEFAULT_RUN_DIRECTORY: &str = ".metewand";

pub fn main() -> ExitCode {
    let arguments = env::args_os().skip(1).collect::<Vec<_>>();
    let output_format = output_format_hint(&arguments);
    let result = command_line(arguments).and_then(run);

    match result {
        Ok(result) => write_success(result, output_format),
        Err(error) if error.exit_code == EXIT_SUCCESS => ExitCode::SUCCESS,
        Err(error) => write_failure(&error, output_format),
    }
}

fn write_stdout(
    write: impl FnOnce(&mut io::BufWriter<io::StdoutLock<'_>>) -> io::Result<()>,
) -> io::Result<()> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    let result = write(&mut output).and_then(|()| output.flush());
    if result.is_err() {
        // A failed serialization or write may have left an incomplete record.
        let _ = output.into_parts();
    }
    result
}

// Output can be blocked in the kernel while the coordinator settles attempts.
// A detached writer owns its data and never locks Rust's global stdout buffer.
#[cfg(unix)]
static RUN_STDOUT_INCOMPLETE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn run_output(task: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    use std::{sync::mpsc, time::Duration};

    let (done, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("metewand-output".into())
        .spawn(move || {
            let _ = done.send(task());
        })?;
    loop {
        match result.recv_timeout(Duration::from_millis(25)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("output writer stopped"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) if crate::runtime::run_stop::requested() => {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
}

#[cfg(unix)]
fn run_stdout(
    write: impl FnOnce(&mut io::BufWriter<std::fs::File>) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    use std::sync::atomic::Ordering::Relaxed;
    if RUN_STDOUT_INCOMPLETE.load(Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let file = std::fs::File::from(rustix::io::dup(io::stdout())?);
    let result = run_output(move || {
        let mut output = io::BufWriter::new(file);
        let result = write(&mut output).and_then(|()| output.flush());
        if result.is_err() {
            let _ = output.into_parts();
        }
        result
    });
    if result.is_err() {
        RUN_STDOUT_INCOMPLETE.store(true, Relaxed);
    }
    result
}

fn write_success(result: CommandResult, format: OutputFormat) -> ExitCode {
    #[cfg(unix)]
    if crate::runtime::run_stop::enabled() {
        use crate::runtime::{run::RunError, run_stop};
        if !run_stop::requested() {
            let code = result.exit_code();
            let diagnostics = result.diagnostics();
            let written = (|| {
                if !diagnostics.is_empty() {
                    let mut stderr = std::fs::File::from(rustix::io::dup(io::stderr())?);
                    run_output(move || stderr.write_all(diagnostics.as_bytes()))?;
                }
                if run_stop::requested() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                run_stdout(move |output| write_result(output, &result, format))
            })();
            if !run_stop::requested() {
                return match written {
                    Ok(()) => ExitCode::from(code),
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
                    Err(error) => write_failure(
                        &CommandError::output_write(format!(
                            "failed to write command output: {error}"
                        )),
                        format,
                    ),
                };
            }
            // A final result cannot share a stream with a terminal diagnostic.
            RUN_STDOUT_INCOMPLETE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        return write_failure(&CommandError::execution(&RunError::Interrupted), format);
    }
    let _ = io::stderr().write_all(result.diagnostics().as_bytes());
    match write_stdout(|output| write_result(output, &result, format)) {
        Ok(()) => ExitCode::from(result.exit_code()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::from(EXIT_SUCCESS),
        Err(error) => {
            let diagnostic =
                CommandError::output_write(format!("failed to write command output: {error}"));
            let _ = io::stderr().write_all(diagnostic.diagnostic.render_human().as_bytes());
            ExitCode::from(diagnostic.exit_code)
        }
    }
}

fn write_failure(error: &CommandError, output_format: OutputFormat) -> ExitCode {
    #[cfg(unix)]
    if crate::runtime::run_stop::requested() {
        let mut stderr_output = error.diagnostic.render_human();
        if output_format.is_machine()
            && error.report_on_stdout()
            && let Ok(output) = render_diagnostic(&error.diagnostic, output_format)
            && run_stdout({
                let output = output.clone();
                move |writer| writer.write_all(output.as_bytes())
            })
            .is_err()
        {
            stderr_output = output;
        }
        // If both streams are redirected to the same destination, writing to
        // stderr would still append to an abandoned stdout record.
        let same_destination = rustix::fs::fstat(io::stdout())
            .and_then(|out| {
                rustix::fs::fstat(io::stderr())
                    .map(|err| out.st_dev == err.st_dev && out.st_ino == err.st_ino)
            })
            .unwrap_or(false);
        if !(same_destination && RUN_STDOUT_INCOMPLETE.load(std::sync::atomic::Ordering::Relaxed))
            && let Ok(fd) = rustix::io::dup(io::stderr())
        {
            let _ = run_output(move || std::fs::File::from(fd).write_all(stderr_output.as_bytes()));
        }
        return ExitCode::from(error.exit_code);
    }
    if output_format.is_machine() && error.report_on_stdout() {
        match render_diagnostic(&error.diagnostic, output_format) {
            Ok(output) => {
                if let Err(write_error) = io::stdout().write_all(output.as_bytes())
                    && write_error.kind() != io::ErrorKind::BrokenPipe
                {
                    let diagnostic = CommandError::output_write(format!(
                        "failed to write structured diagnostic: {write_error}"
                    ));
                    let _ = io::stderr().write_all(diagnostic.diagnostic.render_human().as_bytes());
                    return ExitCode::from(diagnostic.exit_code);
                }
            }
            Err(serialization_error) => {
                let diagnostic = CommandError::internal(format!(
                    "failed to serialize structured diagnostic: {serialization_error}"
                ));
                let _ = io::stderr().write_all(diagnostic.diagnostic.render_human().as_bytes());
                return ExitCode::from(diagnostic.exit_code);
            }
        }
    }
    let _ = io::stderr().write_all(error.diagnostic.render_human().as_bytes());
    ExitCode::from(error.exit_code)
}

// Help and parse errors can occur before Clap returns its global output option.
fn output_values(arguments: &[OsString]) -> impl Iterator<Item = Option<&OsStr>> {
    arguments
        .iter()
        .enumerate()
        .take_while(|(_, argument)| *argument != "--")
        .filter_map(|(index, argument)| {
            if argument == "--output" {
                Some(arguments.get(index + 1).map(OsString::as_os_str))
            } else {
                argument
                    .to_str()
                    .and_then(|argument| argument.strip_prefix("--output="))
                    .map(|value| Some(OsStr::new(value)))
            }
        })
}

fn output_format_hint(arguments: &[OsString]) -> OutputFormat {
    output_values(arguments)
        .flatten()
        .filter_map(|value| value.to_str().and_then(OutputFormat::parse))
        .last()
        .unwrap_or(OutputFormat::Human)
}

fn command_line(arguments: Vec<OsString>) -> Result<Vec<OsString>, CommandError> {
    // Keep --output global even for Clap's built-in help command, which
    // otherwise parses options after `help` as subcommand names.
    let mut command_line = vec![OsString::from("metewand")];
    let mut selected = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            command_line.push(argument);
            command_line.extend(arguments);
            break;
        }
        let value = if argument == "--output" {
            arguments.next().ok_or_else(|| {
                CommandError::usage(
                    "missing_output_format",
                    "`--output` requires one of `human`, `json`, or `jsonl`.",
                )
            })?
        } else if let Some(value) = argument
            .to_str()
            .and_then(|arg| arg.strip_prefix("--output="))
        {
            OsString::from(value)
        } else {
            command_line.push(argument);
            continue;
        };
        let value = value.to_str().ok_or_else(|| {
            CommandError::usage(
                "invalid_output_format",
                "the `--output` value is not valid UTF-8",
            )
        })?;
        if OutputFormat::parse(value).is_none() {
            return Err(CommandError::usage(
                "invalid_output_format",
                format!("unknown output format `{value}`; expected `human`, `json`, or `jsonl`"),
            ));
        }
        if selected.replace(OsString::from(value)).is_some() {
            return Err(CommandError::usage(
                "duplicate_output_format",
                "`--output` may be supplied at most once",
            ));
        }
    }
    if let Some(value) = selected {
        command_line.splice(1..1, [OsString::from("--output"), value]);
    }
    Ok(command_line)
}

fn run(command_line: Vec<OsString>) -> Result<CommandResult, CommandError> {
    let cli = match Cli::try_parse_from(command_line) {
        Ok(cli) => cli,
        Err(error) if error.kind() == ErrorKind::DisplayHelp => {
            return Ok(CommandResult::help(error.to_string()));
        }
        Err(error) if error.kind() == ErrorKind::DisplayVersion => {
            return Ok(CommandResult::version(env!("CARGO_PKG_VERSION")));
        }
        Err(error) => return Err(usage_error(&error)),
    };

    let output_format = OutputFormat::parse(&cli.output).expect("validated output format");
    match cli.command {
        None => Ok(CommandResult::help(
            Cli::command().render_long_help().to_string(),
        )),
        Some(Command::Init(args)) => authoring::init_command(args),
        Some(Command::Scaffold(args)) => authoring::scaffold_command(args),
        Some(Command::Schema { name }) => schema_command(name.as_deref()),
        Some(Command::Check(args)) => check_command(args),
        Some(Command::Plan(args)) => plan_command(args),
        Some(Command::Lock(args)) => locking::command(args),
        Some(Command::Run(args)) => execution::command(args, output_format),
        Some(Command::Recover(args)) => execution::recover_command(&args.output_dir),
        Some(Command::Status(args)) => inspection::command("status", args, None),
        Some(Command::Explain {
            id,
            inspection: args,
        }) => inspection::command("explain", args, Some(id)),
        Some(Command::Export(args)) => export::command(args),
        Some(Command::Cache { operation }) => cache::command(operation),
        Some(Command::Archive { operation }) => archive::command(operation),
        Some(Command::Bundle(args)) => bundling::command(args),
    }
}

fn usage_error(error: &clap::Error) -> CommandError {
    let argument = match error.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(argument)) => argument.split_ascii_whitespace().next(),
        Some(ContextValue::Strings(arguments)) if arguments.len() == 1 => {
            arguments[0].split_ascii_whitespace().next()
        }
        _ => None,
    };
    let code = match (error.kind(), argument) {
        (ErrorKind::InvalidSubcommand, _) => "unknown_command",
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, Some("[EXPERIMENT]...")) => {
            "invalid_experiment_name"
        }
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, Some("[PATH]")) => {
            "invalid_init_path"
        }
        (
            ErrorKind::InvalidValue | ErrorKind::ValueValidation,
            Some("--implementation" | "--dataset" | "--problem"),
        ) => "missing_filter_name",
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, Some("--experiment")) => {
            "missing_experiment_name"
        }
        (ErrorKind::InvalidValue | ErrorKind::ValueValidation, Some("--max-attempts")) => {
            "invalid_max_attempts"
        }
        (ErrorKind::ArgumentConflict, Some("--verbose")) => "duplicate_verbose_flag",
        _ => "unexpected_argument",
    };
    let message = error.to_string();
    let message = message.trim_end();
    CommandError::usage(code, message.strip_prefix("error: ").unwrap_or(message))
}

fn schema_command(name: Option<&str>) -> Result<CommandResult, CommandError> {
    let Some(name) = name else {
        return Ok(CommandResult::schema_list());
    };
    PublicSchema::from_slug(name)
        .map(CommandResult::schema_document)
        .ok_or_else(|| {
            let names = PUBLIC_SCHEMAS
                .iter()
                .map(|schema| schema.slug())
                .collect::<Vec<_>>()
                .join(", ");
            CommandError::usage(
                "unknown_schema",
                format!("unknown public schema `{name}`; expected one of {names}"),
            )
        })
}

impl SelectionArgs {
    fn into_selection(self) -> (PathBuf, Vec<String>, CandidateFilters) {
        let mut experiments = self.positional_experiments;
        experiments.extend(self.experiment);
        let filters = CandidateFilters {
            implementations: self.implementation,
            datasets: self.dataset,
            problems: self.problem,
        };
        (self.manifest, experiments, filters)
    }
}

fn check_command(args: CheckArgs) -> Result<CommandResult, CommandError> {
    let runtime = runtime_config::load(args.runtime_config.as_deref())?;
    let (manifest, experiments, filters) = args.selection.into_selection();
    let repository =
        check_repository(&manifest).map_err(|error| CommandError::repository("check", &error))?;
    crate::runtime::runtime_config::validate_runtime_config(&repository, &runtime)
        .map_err(runtime_config::error)?;
    let mut result = CommandResult::check(&repository);
    let plan = repository
        .selected_logical_plan(&experiments, &filters)
        .map_err(|error| selected_plan_error("check", error))?;
    if args.workers {
        #[cfg(any(unix, windows))]
        {
            let report = crate::runtime::run::check_repository_workers_with_runtime(
                &repository,
                &plan,
                &runtime,
            )
            .map_err(|error| CommandError::worker_check(&error))?;
            result.set_worker_check(report);
        }
        #[cfg(not(any(unix, windows)))]
        return Err(CommandError::unsupported(
            "worker checks require POSIX protocol pipes",
            "Run on a supported POSIX host.",
        ));
    }
    Ok(result)
}

fn plan_command(args: PlanArgs) -> Result<CommandResult, CommandError> {
    let (manifest, experiments, filters) = args.selection.into_selection();
    let repository =
        check_repository(&manifest).map_err(|error| CommandError::repository("plan", &error))?;
    let plan = repository
        .selected_logical_plan(&experiments, &filters)
        .map_err(|error| selected_plan_error("plan", error))?;
    Ok(CommandResult::plan(&repository, &plan, args.verbose))
}

fn selected_plan_error(
    command: &'static str,
    error: crate::runtime::repository::SelectedPlanError,
) -> CommandError {
    use crate::runtime::repository::SelectedPlanError;
    match error {
        SelectedPlanError::Experiment(message) => {
            CommandError::usage("invalid_experiment_selection", message)
        }
        SelectedPlanError::Candidate(message) => {
            CommandError::usage("invalid_candidate_selection", message)
        }
        SelectedPlanError::Planning(error) => CommandError::planning(command, &error),
    }
}
