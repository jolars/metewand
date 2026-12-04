use std::path::Path;

use crate::{
    cli::output::CommandError,
    protocol::RuntimeSettings,
    runtime::runtime_config::{RuntimeConfigError, load_runtime_config},
};

pub(super) fn load(path: Option<&Path>) -> Result<RuntimeSettings, CommandError> {
    Ok(path
        .map(load_runtime_config)
        .transpose()
        .map_err(error)?
        .unwrap_or_default())
}

pub(super) fn error(error: RuntimeConfigError) -> CommandError {
    CommandError::runtime_config(&error)
}
