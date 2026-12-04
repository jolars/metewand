use std::{io, path::Path};

use clap::{Command, CommandFactory};
use clap_complete::{Generator, Shell};
use clap_mangen::Man;

use super::{
    args::Cli,
    output::{CommandError, CommandResult, CompletionsResult, ManpagesResult},
};
use crate::runtime::publication::rename_no_replace;

pub(super) fn completions(shell: Shell) -> Result<CommandResult, CommandError> {
    let mut command = Cli::command().bin_name("metewand");
    command.build();
    let mut script = Vec::new();
    shell.try_generate(&command, &mut script).map_err(|error| {
        CommandError::internal(format!("could not generate completions: {error}"))
    })?;
    Ok(CommandResult::Completions(CompletionsResult {
        command: "completions",
        filename: shell.file_name("metewand"),
        text: String::from_utf8(script).expect("Clap generates UTF-8 scripts"),
    }))
}

pub(super) fn manpages(destination: &Path) -> Result<CommandResult, CommandError> {
    let Some(name) = destination.file_name() else {
        return Err(CommandError::usage(
            "invalid_manpage_directory",
            "`--output-dir` must name a new directory.",
        ));
    };
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output_error = |error| {
        CommandError::output_write(format!(
            "could not write manual pages to {}: {error}",
            destination.display()
        ))
    };
    let stage = tempfile::tempdir_in(parent).map_err(output_error)?;

    // Building the tree assigns full command names and propagates global options.
    let mut root = Cli::command().disable_help_subcommand(true);
    root.build();
    let mut filenames = Vec::new();
    write_manpages(root, stage.path(), &mut filenames).map_err(output_error)?;
    rename_no_replace(stage.path(), &parent.join(name)).map_err(output_error)?;
    let _ = stage.keep();
    filenames.sort();
    Ok(CommandResult::Manpages(ManpagesResult {
        command: "manpages",
        output_directory: destination.to_string_lossy().into_owned(),
        filenames,
    }))
}

fn write_manpages(
    mut command: Command,
    directory: &Path,
    filenames: &mut Vec<String>,
) -> io::Result<()> {
    for subcommand in command.get_subcommands().filter(|cmd| !cmd.is_hide_set()) {
        write_manpages(subcommand.clone(), directory, filenames)?;
    }
    // Use the CLI synopsis so required options include their value names.
    let usage = command.render_usage().to_string();
    if let Some(usage) = usage.strip_prefix("Usage: ") {
        command = command.override_usage(usage.to_owned());
    }
    let page = Man::new(command).source(concat!("metewand ", env!("CARGO_PKG_VERSION")));
    page.generate_to(directory)?;
    filenames.push(page.get_filename());
    Ok(())
}
