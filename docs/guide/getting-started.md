# Getting started

This guide installs Metewand and runs a complete benchmark. You need Linux,
macOS, or Windows x64 or ARM64, plus Python 3.11 or later. On ARM64, use
Windows 11. Put Python on `PATH`.

## Install

### Prebuilt CLI

Starting with the next release, use the command for your operating system to
install the latest prebuilt CLI.

::: code-group

```sh [Linux and macOS]
curl --proto '=https' --tlsv1.2 -LsSf https://metewand.org/install | sh
```

```powershell [Windows (PowerShell)]
irm https://metewand.org/install.ps1 | iex
```

:::

The installers support x64 and ARM64 on Linux and macOS, and x64 on Windows.
Native Windows 11 ARM64 installation starts with the next release. To install
manually on Windows ARM64, download `metewand-aarch64-pc-windows-msvc.zip`.
They place `metewand` in Cargo's binary directory, normally `~/.cargo/bin`.
Restart your shell if `metewand` is not on `PATH`, then run `metewand --version`
to check the installation. You can also download archives and checksums from
[GitHub Releases](https://github.com/jolars/metewand/releases).

Install worker packages separately. Python, R, and the CLI have independent
release numbers; compatibility follows binding API version 1. The CLI supplies
its worker adapters, so compatible CLI upgrades do not require package updates.
For development from a checkout, build and install the components below.

### From crates.io

Starting with the next release, install the CLI with Rust 1.98.0 or later:

```sh
cargo install metewand --locked
```

Cargo compiles the `metewand` executable and installs it in Cargo's binary
directory. Windows builds require the MSVC Rust toolchain and Visual Studio C++
build tools, including the Windows SDK. Install worker packages separately.

### With Nix

On x64 or ARM64 Linux or Apple Silicon macOS with Nix flakes enabled, install
the CLI with:

```sh
nix profile add github:jolars/metewand
```

To try the CLI without installing it, run:

```sh
nix run github:jolars/metewand -- --version
```

The package includes manual pages and completions for Bash, Fish, and Zsh.
Install worker packages separately.

### From source

Source builds require Git and Rust 1.98.0. Windows builds use the MSVC Rust
toolchain and the Visual Studio C++ build tools, including the Windows SDK.

```sh
git clone https://github.com/jolars/metewand.git
cd metewand
cargo install --locked --path .
python3 -m venv .venv
. .venv/bin/activate
python3 -m pip install ./packages/python
```

On Windows, run these commands in PowerShell instead:

```powershell
git clone https://github.com/jolars/metewand.git
cd metewand
cargo install --locked --path .
python -m venv .venv
.\.venv\Scripts\Activate.ps1
python -m pip install ./packages/python
```

If your PowerShell policy prevents activation, put the environment on `PATH` for
the current session with `$env:Path = "$PWD\.venv\Scripts;$env:Path"`.

Keep this environment active. Workers use its Python interpreter and installed
dependencies. On Windows, the runner resolves the default `python3` launch to
`python.exe` when needed. If you use Nix, `devenv shell` provides the
repository's development tools.

### Command manuals and shell completions

Download and extract a platform archive from
[GitHub Releases](https://github.com/jolars/metewand/releases) to get the
`man/` and `completions/` directories. From a source checkout, `cargo build
--locked` writes these directories under `target/`.

From the extracted archive or the `target/` directory, open the main manual
page or a page for a specific command:

```sh
man ./man/metewand.1
man ./man/metewand-cache-root-add.1
```

Load the completion script for your shell from the same directory:

::: code-group

```bash [Bash]
source ./completions/metewand.bash
```

```zsh [Zsh]
autoload -Uz compinit
compinit
source ./completions/_metewand
```

```fish [Fish]
source ./completions/metewand.fish
```

```powershell [PowerShell]
. ./completions/_metewand.ps1
```

:::

The `completions/` directory also contains `metewand.elv` for Elvish.

## Run an existing benchmark

If someone shares a benchmark repository, install the dependencies described in
its README and open the directory containing `metewand.yaml`. Review and run the
comparison with:

```sh
metewand plan
metewand run
```

A repository can declare several named comparisons, called **experiments**.
Select one by name:

```sh
metewand plan gaussian-regression
metewand run gaussian-regression
```

Without a name, Metewand runs the manifest's `default-experiment` if configured,
otherwise every experiment. Results go in `.metewand/` beside the manifest.
Repeat the same run command to continue unfinished work. Use `metewand status`
to inspect the results.

## Create a benchmark

Choose a new directory:

```sh
metewand init my-benchmark
cd my-benchmark
```

This creates `metewand.yaml` and `benchmark.py`. The starter generates seeded
integers, compares a built-in sum with a loop, and independently checks each
answer's absolute error. Initialization writes the files without installing
dependencies or running benchmark code.

## Check and run

```sh
metewand check
metewand plan
metewand check --workers
metewand run
```

`check` validates the declarations. `plan` shows the expanded comparison and
effective settings. Neither command imports benchmark code or creates run files.
`check --workers` launches the workers to verify imports and function names and
evaluate any declared reference cases. The starter has no reference cases yet.

The run prints a comparison with method names, settings, timings, metrics, and
outcomes. It uses one measurement per method. The default wall time includes
preparation, solving, and result serialization, with startup and independent
evaluation outside that interval.

Metewand saves the run in `.metewand/` beside `metewand.yaml`. Add `.metewand/`
to your repository's `.gitignore`. Use `--output-dir PATH` to choose another
directory.

The starter declares no accuracy target, so completion is `not_required`.
Successful execution means the result passed the configured checks; it does not
establish convergence.

## Inspect and export

```sh
metewand status
metewand export --output-dir .metewand --format csv --destination tables
```

`tables/` contains `results.csv` and `export.json`, which records the export's
lineage. Keep the run directory as the original evidence.

Destination parents must exist. Export destinations must be new directories. To
continue an interrupted run, repeat the run command:

```sh
metewand run
```

Metewand preserves matching accepted measurements and restarts interrupted
attempts automatically. Recorded execution or scientific failures require
`--retry`. Use a new output directory for an independent run. Add
`--output json` to commands when you need machine-readable output.

Use local disks for SQLite run and cache directories. Windows requires local
NTFS. For shared project storage, use the explicit shared backends described
below. Recovery covers abrupt process death; it does not promise recovery from a
machine losing power. The recorded storage evidence identifies the platform's
synchronization and publication behavior.

## Start with R

Use R 4.2 or later and the `jsonlite` package. Metewand's R package contains no
native code and needs no compiler or Rtools. Standard dependencies may contain
native code and follow their own source-installation requirements. On Windows,
put `R.exe` and `Rscript.exe` on `PATH`.

Install `jsonlite` and Metewand into the selected R interpreter's site library;
workers use a private user library. Use a writable R installation or run the
installation commands with permission to write that library.

From the Metewand checkout:

```sh
Rscript --vanilla -e 'install.packages("jsonlite", lib=.Library, repos="https://cloud.r-project.org")'
R CMD INSTALL --library=SITE_LIBRARY packages/r
metewand init my-r-benchmark --language r
cd my-r-benchmark
metewand check --workers
metewand run
```

Replace `SITE_LIBRARY` with the path printed by
`Rscript --vanilla -e 'cat(.Library)'`. Quote that path if it contains spaces.
These R commands also work in PowerShell.

The R starter creates `metewand.yaml` and `benchmark.R`, with the same roles and
defaults as Python. See the [R
package](https://github.com/jolars/metewand/tree/main/packages/r) for
installation details.

## Write your own comparison

Continue with [authoring a benchmark](authoring/index.md) for a hands-on
tutorial using the least-squares example. Run it, change its settings, check
accuracy, and export the results. Linked pages explain the details.

Use `metewand init --empty` if you prefer a blank manifest. Component
[scaffolding](authoring/extending.md#add-components) helps extend it.

## Use shared project storage

Create a run whose durable home can survive the loss of a compute node's local
scratch:

```sh
TMPDIR=/local/scratch metewand run --shared --output-dir /project/benchmark-run
metewand status --output-dir /project/benchmark-run
```

The output directory must be new and its parent must exist. Set `TMPDIR` to an
existing local scratch directory (`TEMP` on Windows). Metewand writes immutable,
versioned coordination records and artifacts to the project directory and keeps
SQLite and worker scratch local. One coordinator can run there at a time.

To continue on another node with the same benchmark sources, inputs, and
prepared environments, repeat the run command with the same output directory.
Existing shared runs are detected automatically, so `--shared` is optional on
resume. Metewand reconstructs local state from published records, preserves
accepted work and profile budgets, and recovers interrupted attempts after their
leases expire. Recorded failures still require `--retry`. Status, explanation,
export, and archive commands read shared runs directly.

Existing SQLite runs keep their current storage format. Choose a new directory
to use shared publication. Shared run storage requires synchronization,
atomic no-replace rename, and writer exclusion across hosts.

On Linux BeeGFS, Metewand also uses a directory claim to coordinate writers
across nodes. When BeeGFS lacks atomic no-replace rename, Metewand publishes
complete journal files with hard links and moves complete artifact directories
under that claim. If a job is killed before it can release the claim, confirm that
the previous coordinator and its workers have stopped. Then remove the empty
`.shared-writer.active` directory inside the shared run with `rmdir` and resume
with the same output directory. For Slurm, check the previous job's terminal
state before removing the claim. Storage-server power loss requires separate
qualification.

### Archive an interrupted run

On Unix, send `SIGUSR1` to the Metewand coordinator to stop scheduling work.
Metewand stops active workers, commits interrupted attempts, and exits with code
5 and the `run_interrupted` diagnostic. Completed measurements and calibration
decisions are available for archiving and resume.

With Slurm, direct the warning signal to the batch process and use `exec` to run
the coordinator in that process. Allow enough warning time for worker cleanup
and durable publication.

```sh
#SBATCH --signal=B:USR1@120
exec metewand run --shared --output-dir /project/benchmark-run
```

After an abrupt stop, run recovery before creating the archive. Recovery starts
no benchmark workers and preserves live attempts until their leases expire. If
recovery exits with code 4 and reports unfinished attempts, repeat it after the
owners have stopped and their leases have expired. On BeeGFS, follow the writer
claim procedure above first.

```sh
metewand recover --output-dir /project/benchmark-run &&
  metewand archive create --output-dir /project/benchmark-run --destination results.tar.gz
```

After a graceful stop, run the archive command directly. Restore with
`metewand archive restore`, then run again with the restored output directory to
continue pending work.

To reuse verified datasets across nodes, initialize a separate Metewand-owned
shared cache, then pass it to each run:

```sh
metewand cache init --shared --cache-dir /project/dataset-cache
TMPDIR=/local/scratch metewand run --shared \
  --output-dir /project/benchmark-run --cache-dir /project/dataset-cache
metewand cache roots --cache-dir /project/dataset-cache
metewand cache gc --cache-dir /project/dataset-cache --dry-run
```

The cache parent must exist. Initialization is idempotent and refuses existing
SQLite caches. Subsequent runs detect the shared cache automatically. Dataset
objects and construction mappings use the same verified formats and scientific
identities as local caches. Workers receive private copies in local scratch. The
shared catalog contains immutable, hash-linked JSON records. Metewand reads
version-1 snapshots and writes version-2 deltas with periodic checkpoints.
Upgrade all hosts that use a shared cache before writing version-2 records. Keep
the entire cache when relocating it.

Each run stores a portable `run-v1:...` retention owner in `.cache-owner.json`.
Keep this file when moving the run directory. Independent runs get different
owners even when they perform the same comparison. Moving either directory or
using another mount point preserves the cache roots. Failed runs retain their
datasets and prepared problem inputs, and deleting a run directory does not
release its roots. Archives and restores do not transfer cache ownership; a
restored run acquires a new owner when it next uses a shared cache.

After deciding that a run no longer needs a dataset, copy its exact object ID
and root name from `cache roots` and release that edge explicitly:

```sh
metewand cache root remove --cache-dir /project/dataset-cache \
  --id tree-v1-SHA256 --root run-v1:OWNER
metewand cache gc --cache-dir /project/dataset-cache --id tree-v1-SHA256
```

Replace the placeholders with the complete values. Collection preserves other
roots and live reader, publisher, and worker-view leases. It validates the whole
selection before deleting anything, retains derivation mappings for verified
reconstruction, and recovers interrupted cleanup on the next collection. Cache
inspection and dry runs leave shared files unchanged. All participating hosts
must honor the same file locks, synchronized publication, and atomic rename;
specific HPC filesystems and storage-server power loss still need qualification.
Catalog snapshots currently retain their complete history; metadata batching for
large runs remains future work.
