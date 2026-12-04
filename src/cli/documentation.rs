use clap::CommandFactory;
use clap_complete::{Generator, Shell};
use clap_mangen::Man;

use super::{
    args::Cli,
    output::{CommandError, CommandResult, GeneratedDocument},
};

pub(super) fn completions(shell: Shell) -> Result<CommandResult, CommandError> {
    let mut command = Cli::command().bin_name("metewand");
    command.build();
    let mut script = Vec::new();
    shell.try_generate(&command, &mut script).map_err(|error| {
        CommandError::internal(format!("could not generate completions: {error}"))
    })?;
    Ok(CommandResult::GeneratedDocument(GeneratedDocument {
        command: "completions",
        filename: shell.file_name("metewand"),
        text: String::from_utf8(script).expect("Clap generates UTF-8 scripts"),
    }))
}

pub(super) fn man(path: &[String]) -> Result<CommandResult, CommandError> {
    // Build the whole tree first so subcommands inherit global options and
    // Clap fills in their full invocation and hyphenated manual page names.
    let mut root = Cli::command().disable_help_subcommand(true);
    root.build();
    let mut command = &root;
    for name in path {
        command = command
            .find_subcommand(name)
            .filter(|subcommand| !subcommand.is_hide_set())
            .ok_or_else(|| {
                CommandError::usage(
                    "unknown_command",
                    format!("unknown command `metewand {}`", path.join(" ")),
                )
            })?;
    }

    let mut command = command.clone();
    // Use the CLI synopsis so required options include their value names.
    let usage = command.render_usage().to_string();
    if let Some(usage) = usage.strip_prefix("Usage: ") {
        command = command.override_usage(usage.to_owned());
    }
    let page = Man::new(command).source(concat!("metewand ", env!("CARGO_PKG_VERSION")));
    let mut roff = Vec::new();
    page.render(&mut roff).map_err(|error| {
        CommandError::internal(format!("could not render manual page: {error}"))
    })?;
    Ok(CommandResult::GeneratedDocument(GeneratedDocument {
        command: "man",
        filename: page.get_filename(),
        text: String::from_utf8(roff).expect("Clap generates UTF-8 manual pages"),
    }))
}
