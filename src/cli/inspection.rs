use std::path::PathBuf;

use super::{
    args::InspectionArgs,
    output::{CommandError, CommandResult},
};

pub(super) fn command(
    command: &'static str,
    args: InspectionArgs,
    id: Option<String>,
) -> Result<CommandResult, CommandError> {
    if let Some(id) = &id
        && !crate::core::inspection::is_inspection_id(id)
    {
        return Err(CommandError::usage(
            "invalid_inspection_id",
            "`explain` requires a complete version-1 stable identity",
        ));
    }
    let manifest = args.manifest.or_else(|| {
        args.output_dir
            .is_none()
            .then(|| PathBuf::from("metewand.yaml"))
    });
    inspect(command, manifest, args.output_dir, id)
}

#[cfg(any(unix, windows))]
fn inspect(
    command: &'static str,
    manifest: Option<PathBuf>,
    mut output_directory: Option<PathBuf>,
    id: Option<String>,
) -> Result<CommandResult, CommandError> {
    let mut inspection = crate::runtime::inspection::Inspection::default();
    if let Some(manifest) = manifest {
        let repository = crate::runtime::repository::check_repository(&manifest)
            .map_err(|error| CommandError::repository(command, &error))?;
        let plan = repository
            .logical_plan()
            .map_err(|error| CommandError::planning(command, &error))?;
        inspection
            .add_repository(&repository, &plan)
            .map_err(|error| CommandError::inspection(&error))?;
        if output_directory.is_none() {
            let default = repository.root.join(super::DEFAULT_RUN_DIRECTORY);
            match default.symlink_metadata() {
                Ok(_) => output_directory = Some(default),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(CommandError::inspection(&error.into())),
            }
        }
    }
    if let Some(output_directory) = output_directory {
        inspection
            .add_store(&output_directory)
            .map_err(|error| CommandError::inspection(&error))?;
    }
    if let Some(id) = id {
        Ok(CommandResult::Explain(Box::new(
            inspection
                .explain(&id)
                .map_err(|error| CommandError::inspection(&error))?,
        )))
    } else {
        Ok(CommandResult::Status(Box::new(inspection.status())))
    }
}

#[cfg(not(any(unix, windows)))]
fn inspect(
    _: &'static str,
    _: Option<PathBuf>,
    _: Option<PathBuf>,
    _: Option<String>,
) -> Result<CommandResult, CommandError> {
    Err(CommandError::unsupported(
        "run inspection currently requires a POSIX host",
        "Inspect this benchmark on a supported POSIX host.",
    ))
}
