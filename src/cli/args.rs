use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueHint, builder::NonEmptyStringValueParser};
use clap_complete::Shell;

use crate::core::{canonical::MAX_SAFE_INTEGER, planning::CandidateFilters};

#[derive(Parser)]
#[command(
    version,
    about = "Run reproducible computational benchmarks",
    after_help = "To start a benchmark: metewand init [PATH]\n\
        Use [EXPERIMENT]... or repeated --experiment NAME to select experiments for check, plan, and run.\n\
        Narrow the selection with --implementation, --dataset, and --problem."
)]
pub(super) struct Cli {
    /// Output format for command results and diagnostics.
    #[arg(long, global = true, value_name = "FORMAT", default_value = "human",
        value_parser = ["human", "json", "jsonl"])]
    pub output: String,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub(super) enum Command {
    /// Create a runnable benchmark without overwriting existing files.
    #[command(override_usage = "metewand init [PATH] [OPTIONS]")]
    Init(InitArgs),
    /// Add a dataset, problem, or implementation to a benchmark.
    Scaffold(ScaffoldArgs),
    /// List public schemas or print one exact versioned schema.
    Schema {
        /// Public schema name. Omit to list schemas.
        #[arg(value_name = "SCHEMA")]
        name: Option<String>,
    },
    /// Check a benchmark repository and optionally verify its workers.
    #[command(
        long_about = "Validate the manifest, contracts, schemas, source bundles, and logical compatibility. Static checks validate the entire manifest. With --workers, launch the workers needed for the selected candidates and evaluate reference cases in temporary storage."
    )]
    Check(CheckArgs),
    /// Show the logical plan without starting workers or writing output.
    Plan(PlanArgs),
    /// Prepare or verify pinned environments and worker launches.
    #[command(
        long_about = "Prepare planned Nix, uv, Docker OCI, and Apptainer SIF environments and atomically update metewand.lock beside the manifest. Native dependency locks must already be complete, and OCI images must be digest-pinned. Use run --locked to verify the prepared environments and launches."
    )]
    Lock(LockArgs),
    /// Execute a benchmark and save its measurements and failures.
    #[command(
        long_about = "Execute a selected comparison using trusted local workers. Continue in the same run directory to reuse accepted measurements, or choose a new directory for an independent run. On Unix, send SIGUSR1 to stop dispatching and settle in-flight attempts. Use recover after an abrupt stop to settle expired attempts without starting workers."
    )]
    Run(RunArgs),
    /// Settle expired attempts in an existing run without starting workers.
    Recover(RunDirectory),
    /// Inspect measurements, retry history, and failure diagnostics.
    Status(InspectionArgs),
    /// Explain a stable identity and its recorded relationships.
    Explain {
        /// Complete version-1 stable identity.
        id: String,
        #[command(flatten)]
        inspection: InspectionArgs,
    },
    /// Export verified results or rebuild the disposable JSON Lines index.
    #[command(
        after_help = "Supply --destination, --rebuild-index, or both. Imported and shared runs support export to a destination. Rebuilding the index requires a writable local run."
    )]
    Export(ExportArgs),
    /// Initialize, verify, or maintain a dataset artifact cache.
    #[command(
        after_help = "Except for init, operations require an existing cache. Shared caches use portable catalog records. Run roots persist until explicitly released."
    )]
    Cache {
        #[command(subcommand)]
        operation: CacheCommand,
    },
    /// Generate a Docker build context for a whole benchmark.
    Bundle(BundleArgs),
    /// Create, verify, import, or restore portable result evidence.
    Archive {
        #[command(subcommand)]
        operation: ArchiveCommand,
    },
    /// Generate shell completions or manual pages.
    Generate {
        #[command(subcommand)]
        artifact: GenerateCommand,
    },
}

#[derive(Subcommand)]
pub(super) enum GenerateCommand {
    /// Print a shell completion script.
    Completions {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Write section 1 manual pages for the CLI and its subcommands.
    Manpages {
        /// New directory for the manual pages. Its parent must exist.
        #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
        output_dir: PathBuf,
    },
}

#[derive(Args)]
pub(super) struct InitArgs {
    /// Destination directory. Defaults to the current directory.
    #[arg(value_name = "PATH", default_value = ".", value_hint = ValueHint::DirPath)]
    pub path: PathBuf,
    /// Worker language. Defaults to Python for runnable starters.
    #[arg(long, value_parser = ["python", "r"], conflicts_with = "empty")]
    pub language: Option<String>,
    /// Create a bare manifest.
    #[arg(long)]
    pub empty: bool,
    /// Report proposed files without writing them.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub(super) struct ScaffoldArgs {
    /// Component to add.
    #[arg(value_parser = ["dataset", "problem", "implementation"])]
    pub component: String,
    /// Name of the new component.
    #[arg(value_parser = NonEmptyStringValueParser::new())]
    pub name: String,
    /// Worker language.
    #[arg(long, default_value = "python", value_parser = ["python", "r", "rust"])]
    pub language: String,
    /// Existing environment. Omit to use the manifest's local default.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub environment: Option<String>,
    /// Existing problem for an implementation.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub problem: Option<String>,
    /// Benchmark manifest.
    #[arg(long, value_name = "PATH", default_value = "metewand.yaml", value_hint = ValueHint::FilePath)]
    pub manifest: PathBuf,
    /// Validate and report proposed changes without writing them.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args)]
pub(super) struct SelectionArgs {
    /// Benchmark manifest.
    #[arg(long, value_name = "PATH", default_value = "metewand.yaml", value_hint = ValueHint::FilePath)]
    pub manifest: PathBuf,
    /// Experiment names. Omit to use the manifest default, or all experiments if it has no default.
    #[arg(value_name = "EXPERIMENT", value_parser = NonEmptyStringValueParser::new())]
    pub positional_experiments: Vec<String>,
    /// Select a named experiment. Combine repeated options and positional names to select a union.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub experiment: Vec<String>,
    /// Select implementations by exact name. Repeat to include multiple names.
    #[arg(long, value_name = "NAME", allow_hyphen_values = true, value_parser = filter_name)]
    pub implementation: Vec<String>,
    /// Select datasets by exact name. Repeat to include multiple names.
    #[arg(long, value_name = "NAME", allow_hyphen_values = true, value_parser = filter_name)]
    pub dataset: Vec<String>,
    /// Select problems by exact name. Different filter categories intersect.
    #[arg(long, value_name = "NAME", allow_hyphen_values = true, value_parser = filter_name)]
    pub problem: Vec<String>,
}

// Let Clap pass option-like tokens to this parser so a missing name is
// reported on the filter itself, even when the next option is unknown.
fn filter_name(name: &str) -> Result<String, &'static str> {
    if name.is_empty() || name.starts_with('-') {
        Err("expected a nonempty filter name")
    } else {
        Ok(name.to_owned())
    }
}

impl SelectionArgs {
    pub fn into_selection(self) -> (PathBuf, Vec<String>, CandidateFilters) {
        let mut experiments = self.positional_experiments;
        experiments.extend(self.experiment);
        let filters = CandidateFilters {
            implementations: self.implementation,
            datasets: self.dataset,
            problems: self.problem,
        };
        (self.manifest, experiments, filters)
    }
}

#[derive(Args)]
pub(super) struct CheckArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    /// Start selected workers to verify capabilities and evaluate reference cases.
    #[arg(long)]
    pub workers: bool,
    /// Local configuration for named download caches.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub runtime_config: Option<PathBuf>,
}

#[derive(Args)]
pub(super) struct PlanArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    /// Show expanded identities, parameters, and slots.
    #[arg(long)]
    pub verbose: bool,
}

#[derive(Args)]
pub(super) struct LockArgs {
    /// Benchmark manifest.
    #[arg(long, value_name = "PATH", default_value = "metewand.yaml", value_hint = ValueHint::FilePath)]
    pub manifest: PathBuf,
    /// Verify the existing lock without fetching, building, or updating it.
    #[arg(long)]
    pub check: bool,
}

#[derive(Args)]
pub(super) struct RunArgs {
    #[command(flatten)]
    pub selection: SelectionArgs,
    /// Run directory. Defaults to .metewand beside the manifest.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub output_dir: Option<PathBuf>,
    /// Separate Metewand cache for verified dataset artifacts.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub cache_dir: Option<PathBuf>,
    /// Local configuration for named download caches.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub runtime_config: Option<PathBuf>,
    /// Narrow the selection by candidate, run, observation, slot, or recorded attempt ID.
    #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
    pub select: Vec<String>,
    /// Maximum number of new attempts in this invocation.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=MAX_SAFE_INTEGER))]
    pub max_attempts: Option<u64>,
    /// Continue an existing run. This is the default behavior.
    #[arg(long)]
    pub resume: bool,
    /// Authorize new attempts for failed or active slots.
    #[arg(long)]
    pub retry: bool,
    /// Create a run with portable coordination records on shared storage and a host-local SQLite view.
    #[arg(long)]
    pub shared: bool,
    /// Verify prepared environments and worker launches against metewand.lock.
    #[arg(long)]
    pub locked: bool,
    /// Show individual measurements, settings, metrics, and profile details.
    #[arg(long)]
    pub verbose: bool,
}

#[derive(Args)]
pub(super) struct RunDirectory {
    /// Existing run directory.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub output_dir: PathBuf,
}

#[derive(Args)]
pub(super) struct InspectionArgs {
    /// Benchmark manifest. Defaults to metewand.yaml if no run directory is supplied.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub manifest: Option<PathBuf>,
    /// Run directory or imported archive collection.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub output_dir: Option<PathBuf>,
}

#[derive(Args)]
pub(super) struct ExportArgs {
    /// Existing run directory or imported archive collection.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub output_dir: PathBuf,
    /// Create a new directory for the export.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub destination: Option<PathBuf>,
    /// Export format. JSON writes a complete snapshot. JSON Lines and CSV write tidy metric rows.
    #[arg(long, default_value = "jsonl", value_parser = ["json", "jsonl", "csv"])]
    pub format: String,
    /// Limit the export to the selected identity. Repeat to select several.
    #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
    pub id: Vec<String>,
    /// Replace the disposable index in a writable local run.
    #[arg(long)]
    pub rebuild_index: bool,
    /// Require complete measurements for selected candidates before writing.
    #[arg(long)]
    pub require_complete: bool,
}

#[derive(Subcommand)]
pub(super) enum CacheCommand {
    /// Initialize a portable shared cache.
    Init {
        #[command(flatten)]
        cache: CacheDirectory,
        /// Use portable coordination records.
        #[arg(long)]
        shared: bool,
    },
    /// Verify exact cached objects.
    Verify {
        #[command(flatten)]
        cache: CacheDirectory,
        /// Exact tree identity. Repeat to verify several objects.
        #[arg(long, required = true, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        id: Vec<String>,
    },
    /// Collect unrooted, unleased objects.
    Gc {
        #[command(flatten)]
        cache: CacheDirectory,
        /// Restrict collection to this tree identity. Repeat to select several.
        #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
        id: Vec<String>,
        /// Report what would be collected without changing the cache.
        #[arg(long)]
        dry_run: bool,
    },
    /// List durable named roots.
    Roots(CacheDirectory),
    /// Protect or release a cached object.
    Root {
        #[command(subcommand)]
        action: CacheRootCommand,
    },
}

#[derive(Args)]
pub(super) struct CacheDirectory {
    /// Metewand artifact cache directory.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub cache_dir: PathBuf,
}

#[derive(Subcommand)]
pub(super) enum CacheRootCommand {
    /// Add a root that protects an object from collection.
    Add(CacheRootArgs),
    /// Release a root protecting an object.
    Remove(CacheRootArgs),
}

#[derive(Args)]
pub(super) struct CacheRootArgs {
    #[command(flatten)]
    pub cache: CacheDirectory,
    /// Durable root name.
    #[arg(long, value_name = "NAME")]
    pub root: String,
    /// Exact tree identity.
    #[arg(long, value_name = "ID", value_parser = NonEmptyStringValueParser::new())]
    pub id: String,
    /// Preview the change without writing it.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand)]
pub(super) enum ArchiveCommand {
    /// Save a run's committed evidence after started attempts have settled.
    Create {
        #[command(flatten)]
        run: RunDirectory,
        /// New .tar.gz archive to write.
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        destination: PathBuf,
    },
    /// Verify an archive or imported collection offline.
    Verify(ArchiveInput),
    /// Import an archive as a read-only collection for inspection and export.
    Import(ArchiveDestination),
    /// Rebuild a resumable run from an archive.
    #[command(
        after_help = "Resuming requires the original benchmark sources, inputs, and compatible prepared environments."
    )]
    Restore(ArchiveDestination),
}

#[derive(Args)]
pub(super) struct ArchiveInput {
    /// Archive to read, or imported collection for verify.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath)]
    pub archive: PathBuf,
    /// Maximum number of archive entries.
    #[arg(long, value_name = "N", default_value_t = 1_000_000,
        value_parser = clap::value_parser!(u64).range(1..=MAX_SAFE_INTEGER))]
    pub max_entries: u64,
    /// Maximum expanded archive size in bytes.
    #[arg(long, value_name = "N", default_value_t = 1 << 40,
        value_parser = clap::value_parser!(u64).range(1..=MAX_SAFE_INTEGER))]
    pub max_bytes: u64,
}

#[derive(Args)]
pub(super) struct ArchiveDestination {
    #[command(flatten)]
    pub input: ArchiveInput,
    /// New destination directory.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub destination: PathBuf,
}

#[derive(Args)]
pub(super) struct BundleArgs {
    /// Benchmark manifest.
    #[arg(long, value_name = "PATH", default_value = "metewand.yaml", value_hint = ValueHint::FilePath)]
    pub manifest: PathBuf,
    /// New build context directory outside the benchmark root.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::DirPath)]
    pub destination: PathBuf,
    /// Base image pinned by digest.
    #[arg(long, value_name = "IMAGE@sha256:DIGEST", value_parser = NonEmptyStringValueParser::new())]
    pub base_image: String,
    /// Exact CLI version to install in the image. Defaults to the current version.
    #[arg(long, value_name = "VERSION", value_parser = NonEmptyStringValueParser::new())]
    pub runner_version: Option<String>,
    /// Install script relative to the manifest.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, value_parser = NonEmptyStringValueParser::new())]
    pub recipe: Option<String>,
    /// Include pattern relative to the manifest. Repeat to add several patterns.
    #[arg(long, value_name = "PATTERN", value_parser = NonEmptyStringValueParser::new())]
    pub include: Vec<String>,
    /// Describe the generated context without writing it.
    #[arg(long)]
    pub dry_run: bool,
}
