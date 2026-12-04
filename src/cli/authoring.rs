use crate::runtime::authoring::{
    init_benchmark_with_options,
    scaffold::{ScaffoldComponent, ScaffoldRequest, WorkerLanguage, scaffold_component},
};

use super::{
    args::{InitArgs, ScaffoldArgs},
    output::{CommandError, CommandResult},
};

pub(super) fn scaffold_command(args: ScaffoldArgs) -> Result<CommandResult, CommandError> {
    let request = ScaffoldRequest {
        component: ScaffoldComponent::parse(&args.component).expect("validated component"),
        name: args.name,
        environment: args.environment,
        language: WorkerLanguage::parse(&args.language).expect("validated worker language"),
        problem: args.problem,
    };
    scaffold_component(&args.manifest, &request, args.dry_run)
        .map(CommandResult::Scaffold)
        .map_err(|error| CommandError::scaffold(&error))
}

pub(super) fn init_command(args: InitArgs) -> Result<CommandResult, CommandError> {
    if args.path.to_str().is_none() {
        return Err(CommandError::usage(
            "invalid_init_path",
            "`init` requires a nonempty UTF-8 directory path",
        ));
    }
    let language = args
        .language
        .as_deref()
        .map(|language| WorkerLanguage::parse(language).expect("validated worker language"))
        .unwrap_or_default();
    init_benchmark_with_options(&args.path, language, args.empty, args.dry_run)
        .map(CommandResult::Init)
        .map_err(|error| CommandError::init(&error))
}
