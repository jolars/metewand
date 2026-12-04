use super::{
    args::ArchiveCommand,
    output::{CommandError, CommandResult},
};

#[cfg(any(unix, windows))]
pub(super) fn command(command: ArchiveCommand) -> Result<CommandResult, CommandError> {
    use super::args::ArchiveInput;
    use crate::runtime::archive::{
        ArchiveLimits, create_archive, import_archive, restore_archive, verify_archive,
    };

    let limits = |input: &ArchiveInput| ArchiveLimits {
        max_entries: input.max_entries,
        max_expanded_bytes: input.max_bytes,
    };
    let report = match command {
        ArchiveCommand::Create { run, destination } => {
            create_archive(&run.output_dir, &destination)
        }
        ArchiveCommand::Verify(input) => verify_archive(&input.archive, limits(&input)),
        ArchiveCommand::Import(args) => {
            import_archive(&args.input.archive, &args.destination, limits(&args.input))
        }
        ArchiveCommand::Restore(args) => {
            restore_archive(&args.input.archive, &args.destination, limits(&args.input))
        }
    }
    .map_err(|error| CommandError::archive(&error))?;
    Ok(CommandResult::Archive(Box::new(report)))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn command(_: ArchiveCommand) -> Result<CommandResult, CommandError> {
    Err(CommandError::unsupported(
        "result archives require a supported host",
        "Use Linux, macOS, or Windows.",
    ))
}
