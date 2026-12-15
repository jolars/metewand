//! Manifest-driven execution of the trusted local Gate-1 vertical path.

mod adaptive;
mod attempt;
mod check;
mod outcomes;
mod paired;
mod profile;

pub use check::{
    ReferenceCaseCheck, WorkerCheck, WorkerCheckError, WorkerCheckReport, check_repository_workers,
    check_repository_workers_for_experiments, check_repository_workers_for_plan,
    check_repository_workers_with_runtime,
};
pub(crate) mod resolution;
mod selection;

use crate::runtime::run_store::{AttemptPhase, RunStore};
use attempt::AttemptExecution;
pub(crate) use outcomes::ProfileProgress;

pub use crate::core::run_output::RunOptions;

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::SystemTime,
};

use crate::core::{
    EXECUTION_SEMANTICS_VERSION,
    canonical::CanonicalJsonError,
    identity::IdentityError,
    manifest::AdaptiveMeasurementRepetitions,
    measurements::ExecutionMeasurements,
    planning::LogicalPlan,
    public_schemas::PublicSchemaCatalogError,
    records::{
        AttemptDiagnostic, ProvenanceRecord, RecordId, ResolvedAttemptSlotRecord,
        RunAttemptOutcome, RunAttemptRecord,
    },
    run_output::{self, RunAttemptStatus, RunDiagnostic, RunEventKind, RunSummary},
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::runtime::{
    fixed_dataset_run::{
        ExecutionTimingPolicy, FixedDatasetRun, FixedDatasetRunError, run_fixed_dataset_in_view,
        run_fixed_dataset_with_session,
    },
    local_tree::LocalTreeHashError,
    publication::{PublicationError, PublicationRequest, SavedData},
    repository::CheckedRepository,
    source_bundle::{SourceBundleError, SourceBundleIdentityError},
    source_resolution::SourceResolutionError,
    worker_output::WorkerOutputError,
    worker_process::WorkerLogLimits,
};

use resolution::{ResolvedCandidate, ResolvedMeasurement, canonical};

pub type RunReport = run_output::RunReport<SavedData>;
pub type RunEvent = run_output::RunEvent<SavedData>;
type RunAttemptOutput = run_output::RunAttemptOutput<SavedData>;
type CalibrationAttemptOutput = run_output::CalibrationAttemptOutput<SavedData>;

/// Host storage settings supplied explicitly for this invocation.
#[derive(Default)]
pub(crate) struct LocalRunSettings<'a> {
    pub cache_directory: Option<&'a Path>,
    pub runtime: crate::protocol::RuntimeSettings,
    pub profile_progress: bool,
}

/// Executes the deterministic schedule with policy-bounded concurrency.
///
/// `output_directory` must name a new directory or an existing durable run store
/// beneath an existing parent.
/// Preflight validates the complete selection before launching any worker or
/// creating that directory. Inputs are copied to private temporary storage;
/// resolved identities bind their contents and normalized launch templates,
/// while actual host paths remain provenance. Every attempt is published before
/// its terminal event. A failed adaptive measurement pauses its own series.
///
/// Starts and terminal events follow deterministic dispatch batches. The sink
/// runs on the calling thread before dispatch and after all attempts in a batch
/// have finished. Sink failure stops further dispatch; already dispatched
/// attempts finish and retain their durably published outcomes.
///
/// # Errors
///
/// Returns a preflight, input, publication, or event-delivery error. Worker and
/// scientific failures instead become typed failed attempts in the report.
pub fn run_repository(
    repository: &CheckedRepository,
    plan: &LogicalPlan,
    output_directory: &Path,
    event_sink: impl FnMut(&RunEvent) -> io::Result<()>,
) -> Result<RunReport, RunError> {
    run_repository_with_cache(repository, plan, output_directory, None, event_sink)
}

/// Executes with an optional explicitly owned persistent artifact cache.
/// Without a cache directory, the run uses an owned temporary cache. Cache
/// creation follows complete selection preflight. Existing completed dataset
/// constructions are verified and reused without launching the materializer.
pub fn run_repository_with_cache(
    repository: &CheckedRepository,
    plan: &LogicalPlan,
    output_directory: &Path,
    cache_directory: Option<&Path>,
    event_sink: impl FnMut(&RunEvent) -> io::Result<()>,
) -> Result<RunReport, RunError> {
    run_repository_with_options(
        repository,
        plan,
        output_directory,
        cache_directory,
        &RunOptions::default(),
        event_sink,
    )
}

/// Transient display metadata, excluded from machine events and persisted evidence.
#[derive(Clone, Debug)]
#[allow(
    dead_code,
    reason = "Native examples compile the runtime without the CLI observer."
)]
pub(crate) enum RunProgress {
    Preparing(PreparationProgress),
    Scheduled(Vec<crate::core::records::RecordId<crate::core::records::LogicalAttemptSlotRecord>>),
    Profiles(ProfileProgress),
    ReusedMeasurementsWithUnverifiedDependencies,
}

/// Transient preparation feedback, excluded from persisted run evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparationProgress {
    pub phase: PreparationPhase,
    pub component: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreparationPhase {
    CalibratingBudget,
    VerifyingEnvironments,
    ResolvingWorkers,
    PreparingDataset,
    PreparingProblem,
    CheckingApplicability,
    OpeningRunStore,
}

/// Executes a selected, bounded invocation, resuming existing durable history.
/// Accepted slots are never reserved again. Restarted attempts get new identities.
pub fn run_repository_with_options(
    repository: &CheckedRepository,
    plan: &LogicalPlan,
    output_directory: &Path,
    cache_directory: Option<&Path>,
    options: &RunOptions,
    event_sink: impl FnMut(&RunEvent) -> io::Result<()>,
) -> Result<RunReport, RunError> {
    let plan = plan
        .clone()
        .select_experiments(
            &options.experiments,
            repository.manifest.default_experiment.as_ref(),
        )
        .map_err(RunError::Selection)?
        .filter_candidates(&options.filters, &repository.planning_catalog)
        .map_err(RunError::Selection)?;
    run_repository_with_progress(
        repository,
        plan,
        output_directory,
        &LocalRunSettings {
            cache_directory,
            ..LocalRunSettings::default()
        },
        options,
        event_sink,
        |_| Ok(()),
    )
}

pub(crate) fn run_repository_with_progress(
    repository: &CheckedRepository,
    plan: LogicalPlan,
    output_directory: &Path,
    settings: &LocalRunSettings<'_>,
    options: &RunOptions,
    mut event_sink: impl FnMut(&RunEvent) -> io::Result<()>,
    mut progress: impl FnMut(&RunProgress) -> io::Result<()>,
) -> Result<RunReport, RunError> {
    crate::runtime::runtime_config::validate_runtime_config(repository, &settings.runtime)
        .map_err(|error| RunError::Unsupported(error.to_string()))?;
    let plan = selection::preselect(plan, options)?;
    let (output_directory, resume) = destination(output_directory)?;
    if resume && options.shared && !crate::runtime::run_store::shared::is_shared(&output_directory)
    {
        return Err(RunError::Unsupported(
            "--shared requires a new output directory or an existing shared run".into(),
        ));
    }
    let cache_directory = settings
        .cache_directory
        .map(|path| {
            let path = if path.is_absolute() {
                path.to_owned()
            } else {
                std::env::current_dir()?.join(path)
            };
            if fs::symlink_metadata(&path).is_ok() {
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return Err(io::Error::other("cache root must be a real directory"));
                }
                fs::canonicalize(&path)
            } else {
                Ok(fs::canonicalize(
                    path.parent()
                        .ok_or_else(|| io::Error::other("cache root needs an existing parent"))?,
                )?
                .join(
                    path.file_name()
                        .ok_or_else(|| io::Error::other("cache root needs a name"))?,
                ))
            }
        })
        .transpose()?;
    progress(&RunProgress::Preparing(PreparationProgress {
        phase: PreparationPhase::VerifyingEnvironments,
        component: repository.manifest.name.to_string(),
    }))?;
    let locked = options
        .locked
        .then(|| crate::runtime::lockfile::VerifiedLock::load(repository, &plan))
        .transpose()?;
    if let Some(lock) = &locked
        && !lock.lock.source.git
        && (output_directory.starts_with(&repository.root)
            || cache_directory
                .as_ref()
                .is_some_and(|p| p.starts_with(&repository.root)))
    {
        return Err(RunError::Unsupported("non-Git locked repositories require output and cache directories outside captured sources".into()));
    }
    if super::run_stop::requested() {
        return Err(RunError::Interrupted);
    }
    let mut resolved = resolution::resolve(
        repository,
        &plan,
        &output_directory,
        cache_directory.as_deref(),
        &settings.runtime,
        locked.as_ref(),
        resolution::SlotSelection {
            reuse_committed_inputs: resume
                && cache_directory.is_none()
                && selection::preselected_ids(&options.selected_ids),
            explicit_ids: !options.selected_ids.is_empty(),
            selected_ids: &options.selected_ids,
        },
        &mut progress,
    )
    .map_err(RunError::from_preparation)?;
    if super::run_stop::requested() {
        return Err(RunError::Interrupted);
    }
    let selected_candidates = plan
        .experiments
        .iter()
        .flat_map(|e| &e.candidates)
        .map(|c| c.candidate.id.to_string())
        .collect::<std::collections::BTreeSet<_>>();
    drop(plan);
    progress(&RunProgress::Preparing(PreparationProgress {
        phase: PreparationPhase::OpeningRunStore,
        component: output_directory.display().to_string(),
    }))?;
    for candidate in &resolved.candidates {
        candidate.validate_destination(&output_directory)?;
    }
    adaptive::bind_groups(&mut resolved.candidates)?;
    paired::bind(&mut resolved)?;
    let mut store = if let Some(store) = resolved.resume_store.take() {
        Some(store)
    } else if resume {
        Some(RunStore::open(&output_directory)?)
    } else {
        None
    };
    let mut selected = std::collections::BTreeSet::new();
    let mut selected_series = std::collections::BTreeSet::new();
    let mut selected_groups = std::collections::BTreeSet::new();
    // An empty resolved run here means the preselected slots were all accepted.
    for id in options
        .selected_ids
        .iter()
        .filter(|_| !resolved.candidates.is_empty())
    {
        let previous = store
            .as_ref()
            .map(|store| store.slots_for_record(id))
            .transpose()?
            .unwrap_or_default();
        let mut matched = resolved.candidates.iter().any(|candidate| {
            candidate.applicability.record.outcome
                == crate::core::applicability::ApplicabilityOutcome::NotApplicable
                && (candidate.logical_selection_ids.contains(id)
                    || candidate.applicability.id.to_string() == *id)
        });
        for &(candidate, measurement) in &resolved.schedule {
            let slot = &resolved.candidates[candidate].measurements[measurement];
            if slot.selection_ids.contains(id) || previous.contains(&slot.attempt_slot) {
                selected.insert((candidate, measurement));
                if let Some((group, _)) = paired::round(slot) {
                    selected_groups.insert(group);
                } else if slot.specification.record.adaptive_measurements.is_some() {
                    selected_series.insert((candidate, slot.specification.id));
                }
                matched = true;
            }
        }
        if !matched {
            return Err(RunError::Selection(format!(
                "selected identity `{id}` matches no measured slot"
            )));
        }
    }
    if !selected_series.is_empty() {
        selected.extend(
            resolved
                .schedule
                .iter()
                .copied()
                .filter(|&(candidate, index)| {
                    selected_series.contains(&(
                        candidate,
                        resolved.candidates[candidate].measurements[index]
                            .specification
                            .id,
                    ))
                }),
        );
    }
    if !selected_groups.is_empty() {
        selected.extend(resolved.schedule.iter().copied().filter(|&(c, i)| {
            paired::round(&resolved.candidates[c].measurements[i])
                .is_some_and(|(group, _)| selected_groups.contains(&group))
        }));
    }
    let is_selected = |position| options.selected_ids.is_empty() || selected.contains(&position);
    if super::run_stop::requested() {
        return Err(RunError::Interrupted);
    }
    if !resume {
        crate::runtime::platform_fs::create_private_directory(&output_directory)?;
        crate::runtime::platform_fs::complete_namespace_change(
            output_directory.parent().expect("destination has a parent"),
        )?;
        store = Some(if options.shared {
            RunStore::open_shared(&output_directory)?
        } else if resolved
            .candidates
            .iter()
            .any(|c| c.fresh_profile.is_some() || c.streaming_profile.is_some())
        {
            RunStore::open_fresh(&output_directory)?
        } else if resolved.candidates.iter().any(|c| c.profile.is_some()) {
            RunStore::open_buffered(&output_directory)?
        } else {
            RunStore::open(&output_directory)?
        });
    }
    let mut store = store.expect("new or resumed store");
    if resume {
        store.recover(attempt::now)?;
    }
    let mut retained = std::collections::BTreeSet::new();
    let mut retain_inputs = |candidate: &resolution::ResolvedCandidate| -> Result<(), RunError> {
        for input in std::iter::once(&candidate.dataset).chain(&candidate.preparation) {
            if retained.insert(input.artifact.digest()) {
                input.artifact.retain_for_run(&output_directory)?;
            }
        }
        Ok(())
    };
    for candidate in &resolved.candidates {
        if candidate.applicability.record.checked_inputs.is_some() {
            store.register_applicability(&candidate.applicability)?;
        }
        if cache_directory.is_some()
            && adaptive::pending(candidate)
            && !candidate.measurements.is_empty()
        {
            retain_inputs(candidate)?;
        }
    }
    let (adaptive_budgets, calibration_attempts, blocked_calibration) = adaptive::calibrate(
        repository,
        &mut resolved,
        &mut store,
        options,
        is_selected,
        &mut progress,
    )?;
    if super::run_stop::requested() {
        return Err(RunError::Interrupted);
    }
    let mut measured_options = options.clone();
    measured_options.max_attempts = options
        .max_attempts
        .map(|n| n.saturating_sub(calibration_attempts.len() as u64));
    let options = &measured_options;
    let mut profile_selection = std::mem::take(&mut resolved.completed_profiles);
    for &(candidate, measurement) in &resolved.schedule {
        if !is_selected((candidate, measurement)) {
            continue;
        }
        let candidate = &resolved.candidates[candidate];
        let slot = &candidate.measurements[measurement];
        if let Some(policy) = candidate.profile_policy() {
            profile_selection.add(
                &candidate.experiment,
                slot.specification.record.problem_instance,
                &slot.provenance_base["comparison"],
                policy,
                slot.attempt_slot,
                slot.specification.id,
                slot.fresh
                    .as_ref()
                    .map(|_| slot.scheduling.comparison_block.measurement_index),
            );
        }
    }
    use crate::runtime::run_store::{SlotDelivery, SlotRegistration};
    // Register fixed slots before dispatch, including those beyond the
    // invocation's attempt bound. Keep each durable transaction bounded.
    const REGISTRATION_BATCH_SIZE: usize = 256;
    let fresh_repetitions = resolved
        .schedule
        .iter()
        .filter(|&&(candidate, measurement)| {
            is_selected((candidate, measurement))
                && !adaptive::pending(&resolved.candidates[candidate])
        })
        .filter_map(|&(candidate, measurement)| {
            let slot = &resolved.candidates[candidate].measurements[measurement];
            slot.fresh.as_ref().map(|_| {
                (
                    candidate,
                    slot.specification.id,
                    slot.scheduling.comparison_block.measurement_index,
                )
            })
        })
        .collect::<std::collections::BTreeSet<_>>();
    let mut registrations = Vec::with_capacity(REGISTRATION_BATCH_SIZE);
    for (index, candidate) in resolved.candidates.iter().enumerate() {
        if let Some(policy) = &candidate.fresh_profile {
            for slot in &candidate.measurements {
                let repetition = slot.scheduling.comparison_block.measurement_index;
                if fresh_repetitions.contains(&(index, slot.specification.id, repetition)) {
                    registrations.push(SlotRegistration {
                        candidate: slot.candidate,
                        specification: &slot.specification,
                        attempt: slot.resolve_attempt(),
                        observations: slot.resolve_observations()?,
                        comparison: None,
                        delivery: SlotDelivery::Fresh(
                            crate::runtime::run_store::fresh::FreshPointRegistration {
                                measurement_index: repetition,
                                control: slot.fresh.as_ref().expect("fresh control"),
                                policy,
                            },
                        ),
                    });
                    if registrations.len() == REGISTRATION_BATCH_SIZE {
                        store.register_slots(registrations.drain(..))?;
                    }
                }
            }
        }
    }
    if !registrations.is_empty() {
        store.register_slots(registrations.drain(..))?;
    }
    let fresh_repetitions = fresh_repetitions.into_iter().collect::<Vec<_>>();
    for batch in fresh_repetitions.chunks(REGISTRATION_BATCH_SIZE) {
        store.publish_fresh_repetitions(
            batch.iter().map(|&(_, run, repetition)| (run, repetition)),
            attempt::now(),
        )?;
    }
    let mut schedule = Vec::new();
    let check_reuse = resume && locked.is_none();
    let mut reused_measurements = false;
    for batch in resolved.schedule.chunks(REGISTRATION_BATCH_SIZE) {
        let mut positions = Vec::with_capacity(batch.len());
        for &(candidate_index, measurement_index) in batch {
            let candidate = &resolved.candidates[candidate_index];
            if !is_selected((candidate_index, measurement_index)) || adaptive::pending(candidate) {
                continue;
            }
            if cache_directory.is_some() {
                retain_inputs(candidate)?;
            }
            let slot = &candidate.measurements[measurement_index];
            // Admit adaptive slots only after the preceding measurements justify them.
            if slot.specification.record.adaptive_measurements.is_some() {
                if check_reuse
                    && !reused_measurements
                    && slot.scheduling.comparison_block.measurement_index == 0
                {
                    reused_measurements = store.slot_is_accepted(slot.attempt_slot)?;
                }
                positions.push(((candidate_index, measurement_index), None));
                continue;
            }
            positions.push((
                (candidate_index, measurement_index),
                Some(slot.attempt_slot),
            ));
            if candidate.fresh_profile.is_none() {
                registrations.push(SlotRegistration {
                    candidate: slot.candidate,
                    specification: &slot.specification,
                    attempt: slot.resolve_attempt(),
                    observations: slot.resolve_observations()?,
                    comparison: candidate
                        .profile_policy()
                        .is_none()
                        .then(|| paired::registration(slot)),
                    delivery: if candidate.streaming_profile.is_some() {
                        SlotDelivery::Streaming
                    } else if candidate.profile.is_some() {
                        SlotDelivery::Buffered
                    } else {
                        SlotDelivery::OneShot
                    },
                });
            }
        }
        if !registrations.is_empty() {
            store.register_slots(registrations.drain(..))?;
        }
        for (position, slot) in positions {
            let Some(slot) = slot else {
                schedule.push(position);
                continue;
            };
            let progress = store.slot_progress(slot)?;
            reused_measurements |= check_reuse && progress.accepted;
            if !progress.accepted
                && progress.disposition.is_none()
                && (progress.attempts == 0 || options.retry || progress.interrupted)
            {
                schedule.push(position);
            }
        }
    }
    if reused_measurements {
        progress(&RunProgress::ReusedMeasurementsWithUnverifiedDependencies)?;
    }
    drop(registrations);
    paired::order(&resolved, &mut schedule);
    selection::rebuild_batches(&mut resolved, schedule)?;
    let mut paired_rounds = paired::PairedRounds::new(&resolved);
    let attempt_slots = resolved.schedule.len();
    let mut profile_progress = settings
        .profile_progress
        .then(|| profile_selection.live_progress(&store))
        .transpose()?
        .filter(|profiles| profiles.counts.total > 0);
    if let Some(profiles) = &profile_progress {
        progress(&RunProgress::Profiles(profiles.counts))?;
    } else {
        let display_bound = options
            .max_attempts
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(usize::MAX);
        progress(&RunProgress::Scheduled(
            resolved
                .schedule
                .iter()
                .take(display_bound)
                .map(|&(candidate, measurement)| {
                    resolved.candidates[candidate].measurements[measurement].logical_slot
                })
                .collect(),
        ))?;
    }
    let mut events = Vec::new();
    emit(
        &mut events,
        &mut event_sink,
        RunEventKind::RunStarted { attempt_slots },
    )?;
    let mut attempts = Vec::new();
    let mut one_shot_failures = 0;
    let mut workers = Vec::new();
    let mut busy_repetitions = std::collections::BTreeSet::new();
    let mut measurement_series = std::collections::BTreeMap::<_, MeasurementSeries>::new();
    for batch in &resolved.batches {
        if super::run_stop::requested() {
            break;
        }
        workers.resize_with(
            batch.lane_count,
            crate::runtime::worker_reuse::ReusableWorker::default,
        );
        if options
            .max_attempts
            .is_some_and(|bound| attempts.len() as u64 >= bound)
        {
            break;
        }
        let mut slots = Vec::new();
        let mut executions = Vec::new();
        for &(candidate, measurement) in &resolved.schedule[batch.slots.clone()] {
            if super::run_stop::requested() {
                break;
            }
            if options
                .max_attempts
                .is_some_and(|bound| (attempts.len() + executions.len()) as u64 >= bound)
            {
                break;
            }
            let slot = &resolved.candidates[candidate].measurements[measurement];
            let repetition = (
                slot.specification.id,
                slot.scheduling.comparison_block.measurement_index,
            );
            if slot.fresh.is_some() && busy_repetitions.contains(&repetition) {
                continue;
            }
            if let Some(round) = paired::round(slot) {
                if !paired_rounds.admit(&resolved, &mut store, slot, round)? {
                    continue;
                }
            } else if let Some(policy) = slot.specification.record.adaptive_measurements {
                let series = measurement_series
                    .entry((candidate, slot.specification.id))
                    .or_default();
                if !series.admit(&store, slot, policy)? {
                    continue;
                }
                store.register_slots([SlotRegistration {
                    candidate: slot.candidate,
                    specification: &slot.specification,
                    attempt: slot.resolve_attempt(),
                    observations: slot.resolve_observations()?,
                    delivery: SlotDelivery::OneShot,
                    comparison: None,
                }])?;
            }
            match AttemptExecution::reserve(&store, slot, options.retry) {
                Ok(Some(execution)) => {
                    slots.push((candidate, measurement));
                    executions.push(execution);
                }
                Ok(None) => (),
                Err(RunError::Store(crate::runtime::run_store::RunStoreError::SequenceBusy)) => {
                    // Stepping past an owned point could reorder this sequence if
                    // its owner finishes before our next batch.
                    busy_repetitions.insert(repetition);
                }
                Err(error) => return Err(error),
            }
        }
        if slots.is_empty() {
            continue;
        }
        for (lane, &(candidate, measurement)) in slots.iter().enumerate() {
            let slot = &mut resolved.candidates[candidate].measurements[measurement];
            let position = slot.concurrency.as_mut().expect("scheduled batch");
            position.batch_size = slots.len();
            position.lane_index = lane;
            slot.execution_provenance = Some(slot.build_provenance()?);
        }
        for &(candidate_index, measurement_index) in &slots {
            let measurement = &resolved.candidates[candidate_index].measurements[measurement_index];
            if let Err(error) = emit(
                &mut events,
                &mut event_sink,
                RunEventKind::AttemptStarted {
                    logical_slot_id: measurement.logical_slot,
                    resolved_slot_id: measurement.attempt_slot,
                },
            ) {
                if super::run_stop::requested() {
                    break;
                }
                return Err(error);
            }
        }
        let completed = execute_batch(
            repository,
            &resolved.candidates,
            &slots,
            &mut executions,
            resolved.private_root.path(),
            &mut workers,
        )?;
        for &(candidate, measurement) in &slots {
            resolved.candidates[candidate].measurements[measurement].execution_provenance = None;
        }
        for (attempt, &(candidate, measurement)) in completed.into_iter().zip(&slots) {
            if attempt.status == RunAttemptStatus::Failed
                && resolved.candidates[candidate].profile_policy().is_none()
            {
                one_shot_failures += 1;
            }
            let attempt = Arc::new(attempt);
            emit(
                &mut events,
                &mut event_sink,
                RunEventKind::AttemptFinished {
                    attempt: Arc::clone(&attempt),
                },
            )?;
            attempts.push(attempt);
            if let Some(profiles) = &mut profile_progress
                && profiles.attempt_finished(
                    &store,
                    &resolved.candidates[candidate],
                    &resolved.candidates[candidate].measurements[measurement],
                )?
            {
                progress(&RunProgress::Profiles(profiles.counts))?;
            }
        }
    }
    if super::run_stop::requested() {
        return Err(RunError::Interrupted);
    }
    let inspection = crate::runtime::inspection::Inspection::read_for_run(&output_directory)
        .map_err(io::Error::other)?;
    let fresh_sequences = inspection.run_fresh_sequences().to_vec();
    let profile_outcomes = profile_selection.summarize(
        &inspection,
        &fresh_sequences,
        options
            .max_attempts
            .is_some_and(|bound| attempts.len() as u64 >= bound),
        blocked_calibration,
        &busy_repetitions,
    );
    if profile_progress.is_some()
        && let Some(outcomes) = &profile_outcomes
    {
        progress(&RunProgress::Profiles(ProfileProgress::from_groups(
            &outcomes.groups,
        )))?;
    }
    let censored_profiles = fresh_sequences
        .iter()
        .filter(|p| p.status == "censored")
        .count();
    let attempt_slots = attempts.len();
    let censored_attempts = attempts
        .iter()
        .filter(|a| a.status == RunAttemptStatus::Censored)
        .count();
    let accepted_attempts = attempts
        .iter()
        .filter(|attempt| attempt.status == RunAttemptStatus::Accepted)
        .count();
    let failed_attempts = attempts
        .iter()
        .filter(|attempt| attempt.status == RunAttemptStatus::Failed)
        .count();
    let superseded_attempts = attempts
        .iter()
        .filter(|attempt| attempt.status == RunAttemptStatus::Superseded)
        .count();
    emit(
        &mut events,
        &mut event_sink,
        RunEventKind::RunFinished {
            censored_attempts,
            accepted_attempts,
            failed_attempts,
            superseded_attempts,
        },
    )?;
    let comparison = inspection.run_comparison_rows(&selected_candidates);
    Ok(RunReport {
        one_shot_failures,
        adaptive_measurements: inspection
            .adaptive_measurements()
            .iter()
            .filter(|series| selected_candidates.contains(&series.candidate_id))
            .cloned()
            .collect(),
        calibration_attempts,
        adaptive_budgets,
        comparison,
        fresh_sequences,
        command: "run",
        benchmark: repository.manifest.name.to_string(),
        manifest_hash: repository.manifest_hash.to_string(),
        output_directory: output_directory
            .to_str()
            .expect("destination was checked for UTF-8")
            .to_owned(),
        attempts,
        events,
        summary: RunSummary {
            profile_outcomes,
            censored_profiles,
            censored_attempts,
            attempt_slots,
            accepted_attempts,
            failed_attempts,
            superseded_attempts,
        },
    })
}

#[derive(Default)]
struct MeasurementSeries {
    previous: Option<RecordId<ResolvedAttemptSlotRecord>>,
    count: u64,
    time_ns: u128,
    blocked: bool,
}

impl MeasurementSeries {
    fn admit(
        &mut self,
        store: &RunStore,
        slot: &ResolvedMeasurement,
        policy: AdaptiveMeasurementRepetitions,
    ) -> Result<bool, RunError> {
        // Advance only through the committed prefix, including after recovery
        // or when another invocation wins a slot's finalization claim.
        if self.blocked {
            return Ok(false);
        }
        if let Some(previous) = self.previous.take() {
            let Some(time) = store.accepted_primary_time(previous)? else {
                self.blocked = true;
                return Ok(false);
            };
            self.count += 1;
            self.time_ns += u128::from(time);
        }
        if policy.stop_reason(self.count, self.time_ns).is_some()
            || slot.scheduling.comparison_block.measurement_index != self.count
        {
            return Ok(false);
        }
        if let Some(time) = store.accepted_primary_time(slot.attempt_slot)? {
            self.count += 1;
            self.time_ns += u128::from(time);
            return Ok(false);
        }
        self.previous = Some(slot.attempt_slot);
        Ok(true)
    }
}

fn execute_batch(
    repository: &CheckedRepository,
    candidates: &[ResolvedCandidate],
    slots: &[(usize, usize)],
    executions: &mut [AttemptExecution],
    private_root: &Path,
    workers: &mut [crate::runtime::worker_reuse::ReusableWorker],
) -> Result<Vec<RunAttemptOutput>, RunError> {
    if let [(candidate, measurement)] = slots {
        return execute(
            repository,
            &candidates[*candidate],
            &candidates[*candidate].measurements[*measurement],
            private_root,
            &mut workers[0],
            &mut executions[0],
        )
        .map(|attempt| vec![attempt]);
    }
    let results = thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut spawn_error = None;
        for (lane, ((&(candidate, measurement), worker), execution)) in
            slots.iter().zip(workers).zip(executions).enumerate()
        {
            let candidate = &candidates[candidate];
            let measurement = &candidate.measurements[measurement];
            match thread::Builder::new()
                .name(format!("metewand-attempt-{lane}"))
                .spawn_scoped(scope, move || {
                    execute(
                        repository,
                        candidate,
                        measurement,
                        private_root,
                        worker,
                        execution,
                    )
                }) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    spawn_error = Some(error);
                    break;
                }
            }
        }
        // Join every dispatched attempt before propagating an error or calling
        // the sink, so neither a failed peer nor completion order loses work.
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or(Err(RunError::ExecutionThreadPanic)))
            .collect::<Vec<_>>();
        match spawn_error {
            Some(error) => Err(RunError::Io(error)),
            None => Ok(results),
        }
    })?;
    results.into_iter().collect()
}

fn execute(
    repository: &CheckedRepository,
    candidate: &ResolvedCandidate,
    measurement: &ResolvedMeasurement,
    private_root: &Path,
    worker: &mut crate::runtime::worker_reuse::ReusableWorker,
    execution: &mut AttemptExecution,
) -> Result<RunAttemptOutput, RunError> {
    if super::run_stop::requested() {
        worker.discard();
        return failed_attempt(
            measurement,
            execution,
            SystemTime::now(),
            "interrupted_attempt",
            "Run stopped before worker dispatch.".into(),
            &ExecutionMeasurements::default(),
        );
    }
    if candidate.profile.is_some() || candidate.streaming_profile.is_some() {
        return profile::execute(
            repository,
            candidate,
            measurement,
            private_root,
            worker,
            execution,
        );
    }
    execution.advance(AttemptPhase::Materializing)?;
    let started_at = SystemTime::now();
    let mut measurements = ExecutionMeasurements {
        materialization_time_ns: candidate.dataset.materialization_time_ns,
        ..ExecutionMeasurements::default()
    };
    execution.advance(AttemptPhase::Starting)?;
    let executor =
        crate::runtime::executor::LocalProcessExecutor::new(std::time::Duration::from_millis(100));
    if let Err(error) = executor.preflight_policy(&candidate.reuse_key.policy) {
        worker.discard();
        return failed_attempt(
            measurement,
            execution,
            started_at,
            "control_preflight_failed",
            error.to_string(),
            &measurements,
        );
    }
    if let Err(error) = candidate.verify() {
        worker.discard();
        return failed_attempt(
            measurement,
            execution,
            started_at,
            input_change_code(&error),
            error.to_string(),
            &measurements,
        );
    }
    let dataset_view = match candidate.dataset.artifact.private_view(private_root) {
        Ok(view) => view,
        Err(error) => {
            return failed_attempt(
                measurement,
                execution,
                started_at,
                "dataset_mutation",
                error.to_string(),
                &measurements,
            );
        }
    };
    let effective_timeout = std::cell::Cell::new(candidate.timing.timeout);
    let problem_view = match candidate
        .preparation
        .as_ref()
        .map(|preparation| preparation.artifact.private_view(private_root))
        .transpose()
    {
        Ok(view) => view,
        Err(error) => {
            worker.discard();
            return failed_attempt(
                measurement,
                execution,
                started_at,
                "dataset_mutation",
                error.to_string(),
                &measurements,
            );
        }
    };
    let request = || FixedDatasetRun {
        problem_view: problem_view.as_ref(),
        observation_control: measurement.fresh.as_ref().map(|f| &f.observation_control),
        dataset_dir: dataset_view.directory(),
        problem_contract_id: &candidate.contract_id,
        problem_parameters: &candidate.problem_parameters,
        problem_semantics: &candidate.problem_semantics,
        implementation_parameters: &candidate.implementation_parameters,
        implementation_seed: measurement.seed,
        implementation_launch: &candidate.implementation.launch,
        implementation_identity: &candidate.implementation.identity,
        evaluator_launch: &candidate.evaluator.launch,
        evaluator_identity: &candidate.evaluator.identity,
        result_schema: &candidate.result_schema,
        metric_schema: &candidate.metric_schema,
        schemas: &repository.schemas,
        private_root,
        timeouts: candidate.timeouts,
        timing: ExecutionTimingPolicy {
            timeout: effective_timeout.get(),
            ..candidate.timing
        },
        log_limits: WorkerLogLimits::new(64 * 1024, 64 * 1024),
    };
    let mut warmups = Vec::new();
    let startup = std::cell::Cell::new(None);
    let result = if candidate.reuse_key.policy.worker_reuse {
        use crate::runtime::worker_reuse::WorkerReuseError;
        let result = worker.run_slot_for_specification(
            candidate.reuse_key.clone(),
            measurement.specification.id,
            || {
                let started = std::time::Instant::now();
                let launched = (|| {
                    let process = crate::runtime::local_worker::launch_trusted_local_worker(
                        &candidate.implementation.launch,
                        private_root,
                        request().log_limits,
                    )
                    .map_err(|source| FixedDatasetRunError::ImplementationLaunch { source })?;
                    crate::runtime::worker_session::WorkerSession::connect(
                        process,
                        crate::protocol::WorkerRole::Implementation,
                        candidate.implementation.identity.clone(),
                        &candidate.reuse_key.selected_capabilities,
                        candidate.timeouts,
                    )
                    .map_err(|source| FixedDatasetRunError::Implementation { source })
                })();
                startup.set(Some(crate::core::measurements::Measurement::elapsed(
                    started.elapsed(),
                    launched.is_ok(),
                )));
                launched
            },
            |session, index| {
                let mut measurements = ExecutionMeasurements::default();
                let mut warmup = request();
                if measurement
                    .specification
                    .record
                    .adaptive_budget_group
                    .is_some()
                {
                    warmup.timing.timeout = Some(candidate.timeouts.execute);
                }
                let result = run_fixed_dataset_with_session(
                    warmup,
                    &dataset_view,
                    &mut measurements,
                    session,
                    None,
                );
                match &result {
                    Ok(result) => warmups.push(json!({
                        "index": index,
                        "resolved_slot_id": measurement.warmups[index as usize].id,
                        "implementation_seed": measurement.seed,
                        "status": "validated",
                        "result": result.result.as_json(), "metrics": result.metrics.as_json(),
                        "measurements": result.measurements,
                    })),
                    Err(error) => warmups.push(json!({
                        "index": index,
                        "resolved_slot_id": measurement.warmups[index as usize].id,
                        "implementation_seed": measurement.seed,
                        "status": "failed", "code": error.failure_kind().code(),
                        "message": error.to_string(), "measurements": measurements,
                    })),
                }
                result.map(|_| ())
            },
            |session| {
                if candidate.fresh_profile.is_some() {
                    effective_timeout.set(
                        execution
                            .reserve_fresh_time(candidate.timing.timeout)
                            .map_err(|error| {
                                FixedDatasetRunError::PrivateDirectory(io::Error::other(
                                    error.to_string(),
                                ))
                            })?,
                    );
                }
                run_fixed_dataset_with_session(
                    request(),
                    &dataset_view,
                    &mut measurements,
                    session,
                    Some(&mut |phase| execution.advance(phase)),
                )
            },
        );
        result.map_err(|error| match error {
            WorkerReuseError::Launch { source }
            | WorkerReuseError::Slot { source }
            | WorkerReuseError::Warmup { source, .. } => source,
            WorkerReuseError::Session(source) => FixedDatasetRunError::Implementation { source },
            WorkerReuseError::Cleanup(source) => FixedDatasetRunError::PrivateDirectory(source),
            error => FixedDatasetRunError::PrivateDirectory(io::Error::other(error.to_string())),
        })
    } else {
        if candidate.fresh_profile.is_some() {
            effective_timeout.set(execution.reserve_fresh_time(candidate.timing.timeout)?);
        }
        run_fixed_dataset_in_view(
            request(),
            &dataset_view,
            &mut measurements,
            Some(&mut |phase| execution.advance(phase)),
        )
    };
    if candidate.fresh_profile.is_some() {
        execution.record_fresh_time(&measurements)?;
    }
    let mut measurement = measurement.clone();
    let mut context = measurement.provenance().as_json().clone();
    if let (Some(policy), Some(fresh)) = (&candidate.fresh_profile, &measurement.fresh) {
        context["fresh_sequence"] = json!({"policy":policy,"measurement_index":measurement.scheduling.comparison_block.measurement_index,"control":fresh});
        if measurement
            .specification
            .record
            .adaptive_budget_group
            .is_some()
        {
            context["scientific_timeout_ns"] = json!(
                effective_timeout
                    .get()
                    .map(|time| time.as_nanos().to_string())
            );
        }
    }
    context["worker_reuse"] = json!({
        "enabled": candidate.reuse_key.policy.worker_reuse,
        "worker_startup_time_ns": startup.get(),
        "filesystem_cache": "clear_all_between_slots",
        "warmups_on_this_attempt": warmups,
    });
    if let Err(
        FixedDatasetRunError::Implementation {
            source:
                crate::runtime::worker_session::WorkerSessionError::ControlEnforcementLost { control },
        }
        | FixedDatasetRunError::Evaluator {
            source:
                crate::runtime::worker_session::WorkerSessionError::ControlEnforcementLost { control },
        },
    ) = &result
    {
        if let Some(controls) = context["controls"].as_array_mut() {
            for record in controls {
                if record["name"].as_str() == Some(control) {
                    record["status"] = json!("unsupported");
                }
            }
        }
        context["control_failure"] =
            json!({"control": control, "code": "control_enforcement_lost"});
    }
    measurement.execution_provenance = Some(canonical(context)?);
    let measurement = &measurement;
    let inputs_verified = candidate.verify();
    if let Err(error) = inputs_verified
        && !matches!(&result, Err(FixedDatasetRunError::DatasetMutation { .. }))
    {
        worker.discard();
        return failed_attempt(
            measurement,
            execution,
            started_at,
            input_change_code(&error),
            error.to_string(),
            &measurements,
        );
    }
    let mut result = match result {
        Ok(result) => result,
        Err(error) => {
            worker.discard();
            return failed_attempt(
                measurement,
                execution,
                started_at,
                error.failure_kind().code(),
                error.to_string(),
                &measurements,
            );
        }
    };
    if candidate.reuse_key.policy.primary_time
        == crate::core::manifest::PrimaryTime::ImplementationTime
        && result.implementation_time_ns.is_none()
    {
        worker.discard();
        return failed_attempt(
            measurement,
            execution,
            started_at,
            "missing_implementation_time",
            "The selected primary clock requires the worker to report implementation_time_ns."
                .into(),
            &measurements,
        );
    }
    if let (Some(policy), Some(fresh)) = (&candidate.fresh_profile, &measurement.fresh) {
        result.completion =
            if let (Some(metric), Some(threshold)) = (&policy.metric, policy.threshold) {
                let Some(value) = result
                    .metrics
                    .as_json()
                    .get(metric)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                else {
                    worker.discard();
                    return failed_attempt(
                        measurement,
                        execution,
                        started_at,
                        "invalid_metrics",
                        "The evaluator did not return a finite numeric target metric.".into(),
                        &measurements,
                    );
                };
                if policy.reaches(value, threshold) {
                    crate::core::records::CompletionStatus::Reached
                } else {
                    crate::core::records::CompletionStatus::NotReached
                }
            } else {
                crate::core::records::CompletionStatus::NotRequired
            };
        result.execution_provenance["profile_observation"] =
            serde_json::to_value(crate::core::profile::FreshObservationRecord {
                delivery: crate::core::profile::FreshDelivery::FreshSequence,
                measurement_basis: if candidate.reuse_key.policy.primary_time
                    == crate::core::manifest::PrimaryTime::ImplementationTime
                {
                    crate::core::profile::FreshMeasurementBasis::WorkerReported
                } else {
                    crate::core::profile::FreshMeasurementBasis::ExecutorObserved
                },
                measurement_index: measurement.scheduling.comparison_block.measurement_index,
                schedule_index: fresh.schedule_index,
                observation_control: fresh.observation_control.clone(),
            })
            .expect("fresh observation evidence");
    }
    result.execution_provenance["environment_class"] = json!(candidate.environment_class());
    result.execution_provenance["controls"] = json!(crate::core::controls::local_control_report(
        &candidate.reuse_key.policy
    ));
    let output_root = execution.output_root();
    let retry_index = execution.retry_index();
    let (attempt, attempt_directory, observation) = execution.publish_result(
        &result,
        PublicationRequest {
            primary_time: candidate.reuse_key.policy.primary_time,
            root: &output_root,
            attempt_slot: measurement.attempt_slot,
            observation_slot: measurement.resolve_anchor()?.id,
            retry_index,
            provenance_data: measurement.provenance().clone(),
        },
    )?;
    let (status, diagnostic) = match &attempt.record.outcome {
        RunAttemptOutcome::Profile { .. } => unreachable!("single-result publisher"),
        RunAttemptOutcome::Censored { .. } => unreachable!("complete result publication"),
        RunAttemptOutcome::Accepted { .. } => (RunAttemptStatus::Accepted, None),
        RunAttemptOutcome::Superseded { .. } => (RunAttemptStatus::Superseded, None),
        RunAttemptOutcome::Failed { diagnostic, .. } => (
            RunAttemptStatus::Failed,
            Some(RunDiagnostic {
                code: diagnostic.code.clone(),
                message: diagnostic.message.clone(),
            }),
        ),
    };
    Ok(RunAttemptOutput {
        observations: vec![],
        logical_slot_id: measurement.logical_slot,
        resolved_slot_id: measurement.attempt_slot,
        attempt_id: attempt.id,
        status,
        observation_id: Some(observation.record.id),
        attempt_directory,
        observation_directory: Some(observation.directory),
        result: Some(observation.result),
        metrics: Some(observation.metrics),
        diagnostic,
    })
}

fn input_change_code(error: &RunError) -> &'static str {
    match error {
        RunError::ArtifactStore(_) => "dataset_mutation",
        _ => "input_changed",
    }
}

fn failed_attempt(
    measurement: &ResolvedMeasurement,
    execution: &mut AttemptExecution,
    started_at: SystemTime,
    code: &str,
    message: String,
    measurements: &ExecutionMeasurements,
) -> Result<RunAttemptOutput, RunError> {
    let diagnostic = RunDiagnostic {
        code: code.to_owned(),
        message: message.clone(),
    };
    let censored = measurement.fresh.is_some()
        && code == "scientific_timeout"
        && execution.fresh_budget_exhausted()?;
    let record = RunAttemptRecord {
        slot: measurement.attempt_slot,
        retry_index: execution.retry_index(),
        outcome: if censored {
            RunAttemptOutcome::Censored {
                reason: "active_time_limit".into(),
                observation: None,
            }
        } else {
            RunAttemptOutcome::Failed {
                diagnostic: AttemptDiagnostic {
                    code: code.to_owned(),
                    message,
                    details: None,
                },
                observation: None,
            }
        },
        started_at,
        finished_at: SystemTime::now(),
        provenance: ProvenanceRecord {
            tool_version: env!("CARGO_PKG_VERSION").to_owned(),
            wire_protocol_version: crate::protocol::WIRE_PROTOCOL_VERSION,
            execution_semantics_version: EXECUTION_SEMANTICS_VERSION,
            data: canonical(
                json!({"context": measurement.provenance().as_json(), "logs_available": false, "measurements": measurements, "storage": crate::runtime::platform_fs::storage_evidence()}),
            )?,
        },
    };
    let attempt = crate::core::identity::identify_record(record)?;
    let attempt_directory = execution.publish_failure(&attempt.record)?;
    Ok(RunAttemptOutput {
        observations: vec![],
        logical_slot_id: measurement.logical_slot,
        resolved_slot_id: measurement.attempt_slot,
        attempt_id: attempt.id,
        status: if censored {
            RunAttemptStatus::Censored
        } else {
            RunAttemptStatus::Failed
        },
        observation_id: None,
        attempt_directory,
        observation_directory: None,
        result: None,
        metrics: None,
        diagnostic: Some(diagnostic),
    })
}

fn emit(
    events: &mut Vec<RunEvent>,
    sink: &mut impl FnMut(&RunEvent) -> io::Result<()>,
    kind: RunEventKind<SavedData>,
) -> Result<(), RunError> {
    let event = RunEvent {
        command: "run",
        sequence: events.len(),
        kind,
    };
    sink(&event).map_err(|error| {
        if super::run_stop::requested() {
            RunError::Interrupted
        } else {
            RunError::Event(error)
        }
    })?;
    events.push(event);
    Ok(())
}

pub fn recover_run(path: &Path) -> Result<crate::core::run_output::RecoveryReceipt, RunError> {
    let (output_directory, existing) = destination(&std::path::absolute(path)?)?;
    if !existing {
        return Err(io::Error::new(io::ErrorKind::NotFound, "run directory does not exist").into());
    }
    let mut store = RunStore::open_existing(&output_directory)?;
    let recovered_attempts = store.recover(attempt::now)?.terminals.len();
    Ok(crate::core::run_output::RecoveryReceipt {
        command: "recover",
        output_directory,
        recovered_attempts,
        remaining_attempts: store.unfinished_attempts()?,
    })
}

fn destination(path: &Path) -> Result<(PathBuf, bool), RunError> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "output directory must name a child directory",
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let destination = fs::canonicalize(parent)?.join(name);
    if destination.to_str().is_none() {
        return Err(RunError::Unsupported(
            "output directory must be UTF-8".to_owned(),
        ));
    }
    let resume = match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.is_dir() => {
            let database = destination.join("run.sqlite3");
            if !crate::runtime::run_store::shared::is_shared(&destination)
                && !fs::symlink_metadata(&database).is_ok_and(|metadata| metadata.is_file())
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "existing output directory is not a Metewand run store",
                )
                .into());
            }
            true
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "output path exists and is not a real directory",
            )
            .into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    Ok((destination, resume))
}

/// A failure outside an individual worker's terminal outcome.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RunError {
    #[error("Run stopped after receiving SIGUSR1.")]
    Interrupted,
    /// A completed pilot round provides no evidence that more time would help.
    #[error(
        "No solver reached the accuracy target in the completed pilot round, and none exhausted its solver time budget."
    )]
    AdaptiveCalibrationStopped {
        group_id: String,
        pilots: Vec<crate::core::adaptive::PilotEvidence>,
    },
    /// Prepared environment evidence is missing, stale, or inconsistent.
    #[error(transparent)]
    Lock(#[from] crate::runtime::lockfile::LockError),
    /// Applicability worker launch failed before measured execution.
    #[error(transparent)]
    ApplicabilityLaunch(#[from] crate::runtime::local_worker::LocalWorkerLaunchError),
    /// Applicability could not be determined.
    #[error(transparent)]
    ApplicabilityCheck(#[from] crate::runtime::worker_session::WorkerSessionError),
    /// Invalid execution selection or bound.
    #[error("{0}")]
    Selection(String),
    /// Durable coordination or publication failed.
    #[error(transparent)]
    Store(#[from] crate::runtime::run_store::RunStoreError),
    /// An internal attempt execution thread panicked after dispatch.
    #[error("an attempt execution thread panicked")]
    ExecutionThreadPanic,
    /// Artifact storage, construction mapping, or private-view creation failed.
    #[error(transparent)]
    ArtifactStore(#[from] crate::runtime::artifact_store::ArtifactStoreError),
    /// Dataset construction or contract validation failed.
    #[error(transparent)]
    Materialization(#[from] crate::runtime::dataset_materialization::MaterializationError),
    /// The selected manifest requires a later execution gate.
    #[error("{0}")]
    Unsupported(String),
    /// An input changed after repository validation or resolution.
    #[error("declared execution inputs changed after validation or during execution")]
    ChangedInput,
    /// Local resolution or output-directory setup failed.
    #[error("run setup failed: {0}")]
    Io(#[from] io::Error),
    /// The event consumer stopped accepting output.
    #[error("failed to deliver run event: {0}")]
    Event(#[source] io::Error),
    /// A canonical identity could not be constructed.
    #[error(transparent)]
    Identity(#[from] IdentityError),
    /// A resolved value is outside the canonical JSON domain.
    #[error(transparent)]
    Canonical(#[from] CanonicalJsonError),
    /// Declared input expansion failed.
    #[error(transparent)]
    Sources(#[from] SourceBundleError),
    /// Declared input hashing failed.
    #[error(transparent)]
    SourceIdentity(#[from] SourceBundleIdentityError),
    /// Source acquisition or independent artifact verification failed.
    #[error(transparent)]
    SourceResolution(#[from] SourceResolutionError),
    /// A private input tree could not be hashed.
    #[error(transparent)]
    Tree(#[from] LocalTreeHashError),
    /// The embedded validation contracts could not be loaded.
    #[error(transparent)]
    PublicSchemas(#[from] PublicSchemaCatalogError),
    /// A fixed dataset does not satisfy its output schema.
    #[error(transparent)]
    Dataset(#[from] WorkerOutputError),
    /// An observation or attempt could not be durably finalized.
    #[error(transparent)]
    Publication(#[from] PublicationError),
}

impl RunError {
    fn from_preparation(error: Self) -> Self {
        use crate::runtime::{
            dataset_materialization::MaterializationError, local_worker::LocalWorkerLaunchError,
            worker_session::WorkerSessionError,
        };
        match error {
            Self::ApplicabilityLaunch(LocalWorkerLaunchError::Interrupted { .. })
            | Self::ApplicabilityCheck(WorkerSessionError::Interrupted { .. })
            | Self::Materialization(
                MaterializationError::Launch(LocalWorkerLaunchError::Interrupted { .. })
                | MaterializationError::Session(WorkerSessionError::Interrupted { .. }),
            ) => Self::Interrupted,
            other => other,
        }
    }
}
