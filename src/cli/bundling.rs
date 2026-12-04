use super::{
    args::BundleArgs,
    output::{CommandError, CommandResult},
};

pub(super) fn command(args: BundleArgs) -> Result<CommandResult, CommandError> {
    let repository = crate::runtime::repository::check_repository(&args.manifest)
        .map_err(|error| CommandError::repository("bundle", &error))?;
    #[cfg(any(unix, windows))]
    {
        let path = |value: String| {
            serde_json::from_value(serde_json::Value::String(value))
                .map_err(|error| CommandError::usage("invalid_bundle_path", error.to_string()))
        };
        let options = crate::runtime::bundling::BundleOptions {
            destination: args.destination,
            base_image: args.base_image,
            runner_version: args
                .runner_version
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
            recipe: args.recipe.map(path).transpose()?,
            includes: args
                .include
                .into_iter()
                .map(path)
                .collect::<Result<_, _>>()?,
            dry_run: args.dry_run,
        };
        let report = crate::runtime::bundling::bundle_repository(&repository, &options)
            .map_err(|error| CommandError::bundling(&error))?;
        Ok(CommandResult::Bundle(Box::new(report)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = repository;
        Err(CommandError::usage(
            "unsupported_bundling",
            "bundling requires Linux, macOS, or Windows",
        ))
    }
}
