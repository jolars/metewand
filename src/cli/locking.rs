use super::{
    args::LockArgs,
    output::{CommandError, CommandResult},
};

pub(super) fn command(
    LockArgs { manifest, check }: LockArgs,
) -> Result<CommandResult, CommandError> {
    #[cfg(any(unix, windows))]
    {
        let repository = crate::runtime::repository::check_repository(&manifest)
            .map_err(|e| CommandError::repository("lock", &e))?;
        let plan = repository
            .logical_plan()
            .map_err(|e| CommandError::planning("lock", &e))?;
        let report = crate::runtime::lockfile::lock_repository(&repository, &plan, check)
            .map_err(|e| CommandError::locking(&e))?;
        Ok(CommandResult::Lock(report))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (manifest, check);
        Err(CommandError::unsupported(
            "Locked execution requires a supported host",
            "Use Linux, macOS, or Windows.",
        ))
    }
}
