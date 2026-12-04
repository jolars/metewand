use std::{fs, io, path::Path};

use clap::CommandFactory;
use clap_complete::{Shell, generate_to};
use clap_mangen::Man;

#[allow(dead_code)] // Only the command definitions are needed by the build.
#[path = "src/cli/args.rs"]
mod args;
#[path = "src/core/canonical/limits.rs"]
mod limits;
use limits::MAX_SAFE_INTEGER;

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/cli/args.rs");
    println!("cargo:rerun-if-changed=src/core/canonical/limits.rs");

    let completions = Path::new("target/completions");
    fs::create_dir_all(completions)?;
    let mut command = args::Cli::command();
    for shell in [
        Shell::Bash,
        Shell::Fish,
        Shell::Zsh,
        Shell::PowerShell,
        Shell::Elvish,
    ] {
        generate_to(shell, &mut command, "metewand", completions)?;
    }

    let man = Path::new("target/man");
    // Replace generated pages so removed commands cannot linger in release archives.
    match fs::remove_dir_all(man) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::create_dir_all(man)?;
    let mut command = args::Cli::command().disable_help_subcommand(true);
    command.build();
    write_manpages(command, man)
}

fn write_manpages(mut command: clap::Command, directory: &Path) -> io::Result<()> {
    for subcommand in command.get_subcommands().filter(|cmd| !cmd.is_hide_set()) {
        write_manpages(subcommand.clone(), directory)?;
    }
    // Use the CLI synopsis so required options include their value names.
    let usage = command.render_usage().to_string();
    if let Some(usage) = usage.strip_prefix("Usage: ") {
        command = command.override_usage(usage.to_owned());
    }
    Man::new(command)
        .source(concat!("metewand ", env!("CARGO_PKG_VERSION")))
        .generate_to(directory)?;
    Ok(())
}
