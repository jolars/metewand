use super::{
    args::RunArgs,
    output::{CommandError, CommandResult, OutputFormat},
};

pub(super) fn command(
    args: RunArgs,
    output_format: OutputFormat,
) -> Result<CommandResult, CommandError> {
    let runtime = super::runtime_config::load(args.runtime_config.as_deref())?;
    let (manifest, experiments, filters) = args.selection.into_selection();
    let options = crate::core::run_output::RunOptions {
        locked: args.locked,
        shared: args.shared,
        selected_ids: args.select,
        experiments,
        filters,
        max_attempts: args.max_attempts,
        retry: args.retry,
    };
    execute(
        &manifest,
        args.output_dir.as_deref(),
        args.cache_dir.as_deref(),
        runtime,
        &options,
        output_format,
        args.verbose,
    )
}

#[cfg(any(unix, windows))]
fn execute(
    manifest: &std::path::Path,
    output_directory: Option<&std::path::Path>,
    cache_directory: Option<&std::path::Path>,
    runtime: crate::protocol::RuntimeSettings,
    options: &crate::core::run_output::RunOptions,
    output_format: OutputFormat,
    verbose: bool,
) -> Result<CommandResult, CommandError> {
    use crate::cli::progress::Progress;
    #[cfg(unix)]
    crate::runtime::run_stop::install().map_err(|error| CommandError::execution(&error.into()))?;
    let started = std::time::Instant::now();
    let progress = Progress::new(output_format == OutputFormat::Human, options.max_attempts);
    progress
        .stage("Checking manifest", manifest.display().to_string())
        .map_err(|e| CommandError::output_write(e.to_string()))?;
    let repository = crate::runtime::repository::check_repository(manifest)
        .map_err(|error| CommandError::repository("run", &error))?;
    let default_output_directory = repository.root.join(super::DEFAULT_RUN_DIRECTORY);
    let output_directory = output_directory.unwrap_or(&default_output_directory);
    progress
        .stage("Planning benchmark", repository.manifest.name.to_string())
        .map_err(|e| CommandError::output_write(e.to_string()))?;
    let plan = repository
        .selected_logical_plan(&options.experiments, &options.filters)
        .map_err(|error| match error {
            crate::runtime::repository::SelectedPlanError::Experiment(error)
            | crate::runtime::repository::SelectedPlanError::Candidate(error) => {
                CommandError::execution(&crate::runtime::run::RunError::Selection(error))
            }
            crate::runtime::repository::SelectedPlanError::Planning(error) => {
                CommandError::planning("run", &error)
            }
        })?;
    progress
        .labels(&repository, &plan)
        .map_err(|e| CommandError::output_write(e.to_string()))?;
    let report = crate::runtime::run::run_repository_with_progress(
        &repository,
        plan,
        output_directory,
        &crate::runtime::run::LocalRunSettings {
            cache_directory,
            runtime,
            profile_progress: output_format == OutputFormat::Human,
        },
        options,
        |event| match output_format {
            OutputFormat::JsonLines => {
                #[cfg(unix)]
                {
                    let event = event.clone();
                    super::run_stdout(move |output| crate::cli::output::write_event(output, &event))
                }
                #[cfg(windows)]
                super::write_stdout(|output| crate::cli::output::write_event(output, event))
            }
            OutputFormat::Human => progress.event(event),
            OutputFormat::Json => Ok(()),
        },
        |preparation| progress.runtime(preparation),
    )
    .map_err(|error| CommandError::execution(&error))?;
    progress
        .finish()
        .map_err(|e| CommandError::output_write(e.to_string()))?;
    Ok(CommandResult::Run {
        report: Box::new(report),
        verbose,
        elapsed: started.elapsed(),
    })
}

#[cfg(not(any(unix, windows)))]
fn execute(
    _: &std::path::Path,
    _: Option<&std::path::Path>,
    _: Option<&std::path::Path>,
    _: crate::protocol::RuntimeSettings,
    _: &crate::core::run_output::RunOptions,
    _: OutputFormat,
    _: bool,
) -> Result<CommandResult, CommandError> {
    Err(CommandError::unsupported(
        "Gate 1 execution requires POSIX protocol pipes",
        "Run this benchmark on a supported POSIX host.",
    ))
}

pub(super) fn recover_command(path: &std::path::Path) -> Result<CommandResult, CommandError> {
    #[cfg(any(unix, windows))]
    {
        crate::runtime::run::recover_run(path)
            .map(CommandResult::Recover)
            .map_err(|error| CommandError::recovery(&error))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(CommandError::unsupported(
            "Run recovery requires a supported host",
            "Use Linux, macOS, or Windows.",
        ))
    }
}
