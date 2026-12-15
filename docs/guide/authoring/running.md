# Run and analyze the comparison

Keep using the least-squares benchmark from the previous pages. You have two
methods that solve the same problem and an evaluator that checks their answers.
Now you can run the comparison, examine the measurements, and export them for
analysis.

## Check the plan {#check-and-start-the-run}

From the directory containing `metewand.yaml`, run:

```sh
metewand check --workers
metewand plan
```

The first command checks the manifest and starts its workers to check that they
can respond correctly. The second shows what Metewand will run. Look for the
methods and datasets you intended to compare, and check how many measurements
you have requested.

A small change to a parameter grid can create a lot more work. Before starting a
large comparison, try a small dataset and a few repetitions. This gives you a
chance to find problems in the code or evaluator while the run is still quick.

## Run the comparison {#keep-the-run-outside-source-bundles}

Save this run in a directory named `comparison-run`:

```sh
metewand run --output-dir comparison-run
```

Choose a new directory for an independent run. Metewand creates it, but its
parent must already exist. If you use an existing Metewand run directory,
Metewand continues that run instead.

Without `--output-dir`, results go in `.metewand/` beside the manifest. Add that
directory to `.gitignore` if you use it. Keep run directories outside the files
you include as worker sources. The walkthrough includes only `benchmark.py`, so
`comparison-run` beside it is suitable.

The command shows its progress and finishes with a summary. In a one-shot
comparison, a method can finish running and still fail its attempt if its
answer misses the accuracy target. The measurements are saved for inspection.

During profile runs, progress shows the current dataset and counts finished
profiles, including how many were censored. Each profile can contain several
fits or observations. On resume, the count includes saved outcomes.

For profile runs, Metewand exits with code `0` when the selected measurements
have valid outcomes. A profile that ends under its stopping policy can be
censored, and a comparison can complete even when every solver misses the
target. The summary shows censoring reasons and how many selected profiles
reached their targets. Use `--verbose` for target attainment by input and
problem setting. JSON and JSON Lines include
these group counts in the final report.

An unresolved profile failure or unfinished selected profile returns code
`5`, including on resume. When `--max-attempts` pauses the remaining selected
work, the summary reports a pause and the command exits with code `0` if the
limit accounts for all outstanding work.

## Understand what gets timed {#choose-what-to-time}

The default timer starts when the worker begins preparing the computation. It
includes loading the shared data, running the method, and converting and writing
the result as JSON. Metewand calls this scope `prepare_and_execute`.

Starting the worker and importing its packages happen before this timer starts.
Generating the shared dataset and independently evaluating the answer also
happen outside the timed interval. Both methods receive the same generated data.

This matters when you interpret a small benchmark. For these tiny inputs,
loading data and writing the answer may take a substantial part of the measured
time. The number describes the work inside the timed interval, which includes
more than the solver's arithmetic.

Use the same timing definition for the methods you compare. If your question
specifically concerns the solver's own computation, see the optional recipe for
[timing the solver](execution.md).

## Read the results {#read-the-output}

Inspect the saved run:

```sh
metewand status --output-dir comparison-run --verbose
```

`status` reads the saved measurements without running the methods again. The
verbose output shows the methods, settings, timings, metrics, and failures.

For this example, look at `objective` and `gradient_inf` alongside the timing.
The objective measures the least-squares loss. The gradient metric is the
largest absolute component of the gradient, which the evaluator compares with
the accuracy target you declared.

If you kept the iteration-limit case from the previous pages, expect it to miss
that target. A coefficient vector can be a valid answer while still being too
inaccurate for the comparison. A fast attempt that misses the target should not
be reported as a successful solution.

## Repeat measurements

A single timing can vary because of other work on the machine. Repeat the same
configured computation to see how much the measurements vary. If you have not
already done so on the [parameters page](parameters.md), add this field to the
existing experiment:

```yaml
measurement-repetitions: 3
```

Keep the experiment's other fields, then run it again:

```sh
metewand plan
metewand run --output-dir comparison-run
```

Metewand keeps matching completed measurements and adds the repetitions that
remain. You do not need to discard the run to request more measurements. Retain
the individual timings when you analyze variation. A retry after a failure is a
separate attempt to obtain a result, rather than an extra measurement
repetition.

### Adapt the number of measurements

For a one-shot experiment, set a minimum and maximum number of measurements and
a target for cumulative measured time.

```yaml
measurement-repetitions:
  min: 5
  max: 30
  min-time-seconds: 2
```

Metewand samples each implementation configuration and seed independently. Once
it has accepted at least five measurements for a series, it stops that series
when their primary timings add up to two seconds or when it accepts the
thirtieth measurement, whichever happens first. The time target uses the clock
selected by `primary-time` and may be fractional. A failed measurement pauses
its series until that slot is retried successfully. Warmups and failed attempts
do not contribute to the count or the time.

`metewand plan` shows all possible slots up to the maximum. The runner registers
one slot at a time for each adaptive series. Resuming uses the accepted
measurements already recorded, and `metewand status` shows the accepted count
and any stopping reason. Changing the adaptive settings starts a new series.
Selecting an individual adaptive slot by ID selects its entire series because
earlier measurements determine whether that slot runs.

### Adapt paired measurements together

Set `paired: true` to sample implementations together:

```yaml
measurement-repetitions:
  min: 5
  max: 30
  min-time-seconds: 2
  paired: true
```

A round measures each applicable implementation configuration on the same
resolved input with the same implementation seed. After five complete rounds,
Metewand stops when every implementation has accumulated two seconds on the
selected primary clock or when the group completes 30 rounds. A round counts
only once Metewand has accepted every member. A pause can leave a round
partially measured. Metewand resumes its unfinished members and uses
`--retry` for recorded failures.

Changing the implementation filters changes the group. A run selection by
member ID selects the whole paired group for that seed. Use `run-order: randomized`
in the execution policy to randomize implementation order within each round.

## Stop and continue {#resume-and-diagnose}

If you need to stop, press Ctrl+C. When you return, repeat the command:

```sh
metewand run --output-dir comparison-run
```

Metewand keeps completed measurements and restarts interrupted attempts from the
beginning. It reuses results when the inputs, declared sources, environment
fingerprints, and policies still match. Choose a new output directory when you
want to start independently.

When a run in an unlocked local environment reuses saved measurements, Metewand
prints a notice on standard error. The local environment fingerprint can match
even after you upgrade an installed package. Use a
[locked worker environment](environments.md) to verify dependencies before reuse.

### Investigate a failure

An attempt that finishes with a recorded failure is not retried automatically.
Start by reading its diagnostic in `status`. Copy the record ID into:

```sh
metewand explain ID --output-dir comparison-run
```

For example, `completion_target_not_reached` means the evaluator found a valid
answer that missed the declared target. In the iteration-limit case, the method
was only allowed one iteration. Running it again with that same limit may
produce the same outcome.

After investigating, you can explicitly request another attempt:

```sh
metewand run --output-dir comparison-run --retry
```

This allows one new attempt for each selected failed measurement. Metewand keeps
the earlier attempts, so you can see the failure history when reviewing the
results.

## Export and analyze the measurements {#export-for-analysis}

Export the run as a CSV table:

```sh
metewand export --output-dir comparison-run --format csv --destination tables
```

Open `tables/results.csv` in your analysis tool. The destination must be a new
directory, and its parent must already exist.

The table includes several kinds of record. Rows with `record_type` set to
`observation` contain the measured results. Check their `completion` values when
comparing methods that have an accuracy target.

One observation can occupy several rows. In this example, `/objective` and
`/gradient_inf` are two metrics from the same measurement. Use the observation's
ID to keep those rows together. They are not two separate repetitions.

Keep failures and missed accuracy targets in your report. Before comparing
timings, check that the methods solved the same problem on the same data with
the same timing definition. Compare accuracy alongside speed, and retain the
individual repetitions when assessing variation.

If you prefer structured data, export JSON instead:

```sh
metewand export --output-dir comparison-run --format json --destination analysis
```

`analysis/results.json` keeps each observation's metrics together in one object.
It also includes attempts and failures. Choose the format that is easier to use
in your analysis code. Export reads the saved run, so you can revisit the
analysis without running the methods again.

Use `--require-complete` to make export fail when selected measurements are
unfinished or have unresolved failures. A profile censored at its configured
active-time limit counts as complete, and the JSON snapshot records its
censoring reason.

JSON snapshot version 2 includes `comparison_blocks` for fixed one-shot
measurements and paired adaptive rounds. Each block lists its members and links
accepted members to their selected observations. Pending, active, and
retry-required members remain visible. Inspect
`unmapped_comparison_slot_ids` for older slots whose saved records lack the
matching coordinates. Use `--analysis-version 1` for readers that require
the version 1 schema. Paired adaptive progress is available in version 2.

Choose a baseline and compare only members with accepted observations under
compatible timing definitions and execution conditions. Report missing members
alongside speedups. A retry can complete a block in a later invocation, so use
the saved timing and execution evidence when the comparison depends on keeping
measurements close in time. See the [Basin example](https://github.com/jolars/metewand/tree/main/examples/adopters#pair-basin-and-gomez)
for a per-block speedup calculation.

## When you need more {#change-how-workers-run}

<span id="share-stored-results"></span>

To send the run to someone else or save it for recovery, [create an
archive](results.md#share-stored-results). An archive keeps the recorded results
and their files together.

<span id="name-an-execution-policy"></span>

If the default timer does not answer your scientific question, [time the
solver](execution.md).

<span id="declare-worker-variables"></span>
<span id="lock-nix-worker-environments"></span>
<span id="lock-uv-worker-environments"></span>

To record and verify the software used by workers, [prepare a locked
environment](environments.md).

<span id="select-a-named-experiment"></span>
<span id="filter-solvers-and-datasets"></span>

Use `metewand run --help` for other command options. The next part covers [other
languages, artifacts, and profiles](extending.md).
