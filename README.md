# Metewand <img src="https://raw.githubusercontent.com/jolars/metewand/refs/heads/main/assets/logo.png" align="right" width="160" alt="A green measuring rod with brass ends" />

[![CI](https://github.com/jolars/metewand/actions/workflows/ci.yml/badge.svg)](https://github.com/jolars/metewand/actions/workflows/ci.yml)
[![arXiv](https://img.shields.io/badge/arXiv-2611.40969-b31b1b)](https://arxiv.org/abs/2611.40969)
[![DOI](https://img.shields.io/badge/DOI-10.5281%2Fzenodo.23699794-blue)](https://doi.org/10.5281/zenodo.23699794)
[![PyPI](https://img.shields.io/pypi/v/metewand)](https://pypi.org/project/metewand/)

Metewand runs reproducible computational benchmarks across languages. It
executes methods as separate processes, evaluates answers independently, and
retains settings, timings, metrics, failures, and provenance.

Start with the Metewand Python or R package: write ordinary functions and
declare your comparison in YAML. The `metewand` CLI checks and runs the
benchmark on Linux, macOS, and Windows x64. Native Windows 11 ARM64 support
starts with the next release.

Read the [overview](docs/guide/overview.md), follow [getting
started](docs/guide/getting-started.md), or read the [authoring
guide](docs/guide/authoring/index.md). The documentation is also available at
<https://metewand.org>.

## Install

Install the prebuilt CLI on Linux or macOS with:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://metewand.org/install | sh
```

On Windows, run this in PowerShell:

```powershell
irm https://metewand.org/install.ps1 | iex
```

Installers place `metewand` in Cargo's binary directory, normally
`~/.cargo/bin`. Archives are also available from [GitHub
Releases](https://github.com/jolars/metewand/releases). Install the Python or R
worker package separately. See [getting started](docs/guide/getting-started.md)
for package installation and source builds.

Rust users can also install the CLI from crates.io with Rust 1.98.0 or later:

```sh
cargo install metewand --locked
```

Nix users can install the CLI with `nix profile add github:jolars/metewand`.
See the [Nix installation guide](docs/guide/getting-started.md#with-nix).

## Try a benchmark

With the CLI and Python worker package
[installed](docs/guide/getting-started.md#install), create and run a starter:

```sh
metewand init my-benchmark
cd my-benchmark
metewand check --workers
metewand run
```

The generated `benchmark.py` compares Python's built-in sum with a loop on
seeded integers and independently checks each answer. The experiment in
`metewand.yaml` declares the comparison:

```yaml
experiments:
  - name: comparison
    problem: sum
    datasets: [numbers]
    implementations: [builtin, loop]
    seed: 7
```

Metewand prints timings and absolute errors and saves the results in
`.metewand/` beside the manifest. Replace the generated functions and edit the
configuration to compare your own methods. Follow the [authoring
guide](docs/guide/authoring/index.md) or adapt the [least-squares
example](examples/least-squares) for a fuller comparison. The [running
guide](docs/guide/authoring/running.md) explains how to repeat measurements and
export results for analysis.

For an existing benchmark repository, open the directory containing
`metewand.yaml` and run `metewand plan`, then `metewand run`. Select a named
comparison with `metewand run gaussian-regression` when the manifest declares
that experiment.

## Citation

If you use Metewand in your research, please cite the paper.

> Larsson, J. (2026). *Metewand: Reproducible Computational Benchmarks Across
> Languages* (arXiv:2611.40969). arXiv. <https://arxiv.org/abs/2611.40969>

```bibtex
@misc{larsson2026metewand,
  title         = {Metewand: Reproducible Computational Benchmarks Across Languages},
  author        = {Larsson, Johan},
  year          = {2026},
  month         = nov,
  number        = {arXiv:2611.40969},
  eprint        = {2611.40969},
  primaryclass  = {cs.MS},
  publisher     = {arXiv},
  doi           = {10.48550/arXiv.2611.40969},
  archiveprefix = {arXiv}
}
```

<details>
<summary>BibLaTeX</summary>

```bibtex
@online{larsson2026metewand,
  title       = {Metewand: Reproducible Computational Benchmarks Across Languages},
  author      = {Larsson, Johan},
  date        = {2026-11-30},
  eprint      = {2611.40969},
  eprinttype  = {arXiv},
  eprintclass = {cs.MS},
  doi         = {10.48550/arXiv.2611.40969},
  pubstate    = {prepublished}
}
```

</details>

For reproducibility, also cite the software release you used. Select that
release in the [Zenodo archive](https://doi.org/10.5281/zenodo.23699794) and
export its citation. The concept DOI `10.5281/zenodo.23699794` identifies
Metewand across all releases.

[CITATION.cff](CITATION.cff) contains the software metadata and preferred paper
citation. The [citation page](https://metewand.org/cite) provides more formats.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution guidelines.

## License

Metewand is licensed under either the Apache License, Version 2.0, or the MIT
license, at your option.
