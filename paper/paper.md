---
title: "Metewand: Reproducible Computational Benchmarks Across Languages"
tags:
  - Rust
  - Python
  - R
  - benchmarking
  - reproducible research
  - scientific computing
authors:
  - name: Johan Larsson
    orcid: 0000-0002-4029-5945
    affiliation: "1"
affiliations:
  - name: Department of Mathematical Sciences, University of Copenhagen, Denmark
    index: 1
    ror: 035b05819
date: 30 November 2026
bibliography: paper.bib
---

# Summary

[Metewand](https://github.com/jolars/metewand) is a framework and command-line
tool for benchmarking computational methods across programming languages. To set
up a benchmark, the researcher specifies which methods to run on which data and
supplies an independent evaluator that checks the answers. Metewand then runs
each method in a separate process and records how long it took, how well its
answer met the evaluation criteria, and whether the run failed. It also records
which data, code, and settings produced each measurement. This makes it possible
to compare both speed and accuracy in problems such as numerical optimization
and statistical estimation. The command-line tool runs on Linux, macOS, and
Windows. The project also includes small Python and R packages that make it
easier to write benchmarks in those languages. Metewand is open source under
either the MIT License or the Apache License, Version 2.0. Its documentation is
available at [metewand.org](https://metewand.org).

# Statement of Need

Benchmarks help researchers decide which algorithms to develop and which
software to use. But for a comparison to be meaningful, the methods studied must
use the same inputs, solve the same problem, and be judged by the same accuracy
criteria. For example, one solver may appear faster because it stops at a looser
tolerance. Another may fail on some of the problems in the benchmark. Both
outcomes matter when constructing a performance profile\ [@dolan2002], which
relies on measurements defined consistently across problems.

These may seem like simple requirements, but the devil is in the details. A
benchmark script often generates data, calls solvers (potentially written in
different languages), measures their runtimes, checks their answers, and
summarizes the results. Each of these steps can matter for the results and for
reproducibility. For example, a data generator may use a random seed that is not
recorded, so the benchmark cannot be repeated. A solver may require a specific
version of a library, and the benchmark may not record which version was used.

In Metewand, the problem defines what the methods should compute, what makes an
answer valid, and what target, if any, it must reach. An independent evaluator
applies the same rules to every implementation. The implementations share the
same data, which the benchmark can load or generate. Problems that need no
external data can omit the dataset. The author chooses which parts of each run
to time, and Metewand records the inputs and settings actually used, the timing
policy, and the outcomes.

# State of the Field

hyperfine runs commands repeatedly and provides warm-ups and statistical
summaries of runtime\ [@hyperfine]. airspeed velocity tracks runtime, memory
use, and custom measurements across versions of a Python package\ [@asv].
IOHprofiler supports experiments with iterative optimization heuristics and
provides tools for comparing them at fixed targets and fixed
budgets\ [@doerr2018].

The closest relative to Metewand is Benchopt, a Python framework that organizes
optimization benchmarks around datasets, objectives, and solvers. Benchopt
supports algorithms written in several languages and can install benchmark
dependencies with Conda\ [@moreau2022]. Metewand makes a similar separation
between the problem and the methods used to solve it. It runs data generators,
methods, and evaluators as separate processes, all using the same versioned
protocol. Benchmark authors can choose the language and software environment for
each worker. For example, they can use renv to set up a local R environment.

Unlike Benchopt, Metewand is not intended to be a collaborative platform for
benchmarks. There is no official collection of benchmarks and no public
repository of benchmark results that users can contribute to.

# Software Design

A benchmark starts with a YAML file called a manifest. It says which data to
use, what problem to solve, and which methods to compare. For example, the
sample size is a setting for a simulated dataset, an accuracy target belongs to
the problem, and an iteration limit belongs to the method. The manifest also
says what to time and how to record progress. Metewand turns grids of parameter
values and named cases into a plan that the author can inspect before running
the benchmark. Figure 1 follows a least-squares comparison from manifest to
measurements.

![The least-squares workflow for two successful runs. Gold boxes with file or
table icons show inputs and outputs. Rounded blue boxes show actions. Each
stopwatch marks a separately timed worker. The same evaluator computes each
fit's objective value and gradient norm from the shared
data.](figures/workflow.png){width=96%}

A compiled program and an R script can take part in the same benchmark. Each
runs in its own process, called a worker, and talks to Metewand through the same
versioned protocol. Workers write their results to files that Metewand checks.
The Python and R packages let authors write ordinary functions to prepare a
method's inputs or solve the problem. Metewand's worker adapters handle the
protocol for those functions.

Metewand checks that a method's answer has the structure the problem requires.
The evaluator computes metrics and applies the problem's rules for a valid
answer. For example, it might reject a solution that violates a constraint. The
evaluator also checks whether the answer meets any accuracy target set by the
problem. Metewand keeps the metrics for valid answers even when they miss the
target. When there is no target, a successful run means the answer passed
validation. Authors can test the evaluator on cases with known answers before
running the benchmark.

By default, Metewand measures the wall time spent preparing the method, running
it, and writing its answer. Metewand builds the shared dataset and starts the
worker before timing the method, then evaluates the answer afterward. If the
problem allows it, the author can include worker startup or start the timer
after preparation. A worker can also time its solver function. Metewand records
that time separately, and some policies can use it as the primary measurement.

To follow a solver's progress, the author can run it from scratch at different
budgets, for example by raising the iteration limit for each run. A solver that
saves intermediate answers can also provide snapshots during a single run. The
evaluator checks each answer independently, and Metewand records how the answers
were collected and which clocks were used.

Metewand gives benchmark settings and the inputs it actually uses stable
identifiers by hashing a standard representation of each. It derives separate
seeds for the data generator, the methods, and the scheduler. The generator and
methods can use their seeds to initialize their own random number generators.
Methods in the same comparison receive the same seed for a given repetition.
Metewand can use the scheduling seed to shuffle their order reproducibly.

When a benchmark stops partway through, Metewand can resume it using the
measurements it has already accepted. If the author retries a failure, Metewand
adds a new attempt to the history. It records attempts separately from
measurements based on valid answers, so researchers can see when a method failed
during execution, missed the target, or yielded an accepted measurement. For
local runs, Metewand uses SQLite transactions to keep the records consistent and
saves result files as immutable artifacts. An archive lets others inspect and
export the results offline without the original checkout.

Before starting workers, Metewand can verify prepared Nix or uv environments
against the evidence in its lockfile. On Linux, it can also check Docker OCI or
Apptainer images against the lockfile before running workers in them. The
lockfile records details such as the digest of a Docker image. Workers may
access the filesystem and network, so Metewand assumes their code can be
trusted. The recorded settings and software help researchers recreate the setup.
Timings can still vary with the hardware and what else the machine is doing.

# Example

The least-squares example compares gradient descent with cyclic coordinate
descent on a simulated dataset. The manifest defines the data generator, the two
methods, and the problem's evaluator. The experiment below brings them together
and sets the random seed.

```yaml
experiments:
  - name: comparison
    problem: least_squares
    datasets: [simulated]
    implementations: [gradient_descent, coordinate_descent]
    seed: 7
```

The evaluator uses the coefficients from each method to compute the objective
value and the gradient norm. A second manifest sets a target for the gradient
norm and supplies cases with known answers to check the evaluator. It also runs
each method for just one iteration. Both methods return valid coefficients in
those runs, and their gradient norms are still above the target.

With the Metewand Python package installed, run these commands from the example
directory to preview the benchmark, run it, inspect the results, and export them
as CSV.

```sh
metewand plan
metewand run
metewand status
metewand export --output-dir .metewand --format csv --destination tables
```

Omit `--format csv` to export JSONL. The manifests are in the [least-squares
example](https://github.com/jolars/metewand/tree/main/examples/least-squares).

A third manifest, `profile.yaml`, follows one solve per method on the same
seeded dataset. At selected iterations, Metewand pauses the worker to
evaluate its current coefficients and stops the run once the gradient norm
meets the target. In Figure 2, cyclic coordinate descent has an earlier
checkpoint at or below the target on this dataset.

![Gradient norm along single solves on the simulated least-squares dataset.
Circles mark independently evaluated checkpoints, and the dotted line marks
the target of $10^{-8}$. Active wall time includes writing checkpoints and
excludes pauses for evaluation.](figures/convergence.png){width=96%}

<!-- # Research Impact Statement -->

# AI Usage Disclosure

OpenAI Codex helped edit this manuscript, assemble the bibliography, and create
the figures.

# Acknowledgements

The inspiration for Metewand came from being a part of the Benchopt project, and
I am grateful to the Benchopt team for their work and for sharing their
experiences.

# References
