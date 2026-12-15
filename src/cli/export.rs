use std::path::PathBuf;

use crate::core::export::ExportFormat;

use super::{
    args::ExportArgs,
    output::{CommandError, CommandResult},
};

pub(super) fn command(mut args: ExportArgs) -> Result<CommandResult, CommandError> {
    if args.destination.is_none() && !args.rebuild_index {
        return Err(CommandError::usage(
            "missing_export_destination",
            "supply `--destination PATH`, `--rebuild-index`, or both",
        ));
    }
    let format = match args.format.as_str() {
        "json" => ExportFormat::Json,
        "jsonl" => ExportFormat::Jsonl,
        "csv" => ExportFormat::Csv,
        _ => unreachable!("validated export format"),
    };
    if args.analysis_version.is_some() && format != ExportFormat::Json {
        return Err(CommandError::usage(
            "invalid_analysis_version",
            "`--analysis-version` requires `--format json`",
        ));
    }
    let legacy_analysis = args.analysis_version.as_deref() == Some("1");
    args.id.sort();
    args.id.dedup();
    export(
        args.output_dir,
        args.destination,
        format,
        args.id,
        args.rebuild_index,
        args.require_complete,
        legacy_analysis,
    )
}

#[cfg(any(unix, windows))]
fn export(
    root: PathBuf,
    destination: Option<PathBuf>,
    format: ExportFormat,
    ids: Vec<String>,
    rebuild_index: bool,
    require_complete: bool,
    legacy_analysis: bool,
) -> Result<CommandResult, CommandError> {
    let results = crate::runtime::export::ResultSet::read(&root)
        .map_err(|error| CommandError::export(&error))?;
    let report = results
        .export_checked(
            destination.as_deref(),
            format,
            &ids,
            rebuild_index,
            require_complete,
            legacy_analysis,
        )
        .map_err(|error| CommandError::export(&error))?;
    Ok(CommandResult::Export(Box::new(report)))
}

#[cfg(not(any(unix, windows)))]
fn export(
    _: PathBuf,
    _: Option<PathBuf>,
    _: ExportFormat,
    _: Vec<String>,
    _: bool,
    _: bool,
    _: bool,
) -> Result<CommandResult, CommandError> {
    Err(CommandError::unsupported(
        "run export currently requires a POSIX host",
        "Export this benchmark on a supported POSIX host.",
    ))
}
