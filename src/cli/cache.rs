use std::path::PathBuf;

use crate::core::cache::CacheOperation;

use super::{
    args::{CacheCommand, CacheRootCommand},
    output::{CommandError, CommandResult},
};

pub(super) fn command(command: CacheCommand) -> Result<CommandResult, CommandError> {
    match command {
        CacheCommand::Init { cache, shared } => {
            if !shared {
                return Err(CommandError::usage(
                    "invalid_cache_options",
                    "`cache init` requires `--shared`",
                ));
            }
            maintain(
                cache.cache_dir,
                CacheOperation::Init,
                Vec::new(),
                None,
                false,
            )
        }
        CacheCommand::Verify { cache, id } => {
            maintain(cache.cache_dir, CacheOperation::Verify, id, None, false)
        }
        CacheCommand::Gc { cache, id, dry_run } => {
            maintain(cache.cache_dir, CacheOperation::Gc, id, None, dry_run)
        }
        CacheCommand::Roots(cache) => maintain(
            cache.cache_dir,
            CacheOperation::Roots,
            Vec::new(),
            None,
            false,
        ),
        CacheCommand::Root { action } => {
            let (operation, args) = match action {
                CacheRootCommand::Add(args) => (CacheOperation::RootAdd, args),
                CacheRootCommand::Remove(args) => (CacheOperation::RootRemove, args),
            };
            maintain(
                args.cache.cache_dir,
                operation,
                vec![args.id],
                Some(&args.root),
                args.dry_run,
            )
        }
    }
}

#[cfg(any(unix, windows))]
fn maintain(
    path: PathBuf,
    operation: CacheOperation,
    ids: Vec<String>,
    root: Option<&str>,
    dry_run: bool,
) -> Result<CommandResult, CommandError> {
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|error| CommandError::usage("cache_directory_unavailable", error.to_string()))?
            .join(path)
    };
    let store = if operation == CacheOperation::Init {
        crate::runtime::artifact_store::ArtifactStore::open_shared(&path)
    } else {
        crate::runtime::artifact_store::ArtifactStore::open_existing(&path)
    }
    .map_err(|error| CommandError::cache(&error))?;
    let result = match operation {
        CacheOperation::Init => store.initialization_report(),
        CacheOperation::Verify => store.verify_targets(&ids),
        CacheOperation::Gc => store.collect(&ids, dry_run),
        CacheOperation::Roots => store.roots(),
        CacheOperation::RootAdd | CacheOperation::RootRemove => store.update_root(
            &ids[0],
            root.expect("validated root"),
            operation == CacheOperation::RootAdd,
            dry_run,
        ),
    }
    .map_err(|error| CommandError::cache(&error))?;
    Ok(CommandResult::Cache(Box::new(result)))
}

#[cfg(not(any(unix, windows)))]
fn maintain(
    _: PathBuf,
    _: CacheOperation,
    _: Vec<String>,
    _: Option<&str>,
    _: bool,
) -> Result<CommandResult, CommandError> {
    Err(CommandError::unsupported(
        "cache maintenance requires a POSIX host",
        "Use a supported POSIX host.",
    ))
}
