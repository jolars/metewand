use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs, io,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::core::{
    EXECUTION_SEMANTICS_VERSION, SCHEDULING_POLICY_VERSION,
    canonical::CanonicalValue,
    identity::{
        CanonicalResource, IdentityRecord, canonical_identity_bytes, identify_canonical,
        identify_record,
    },
    manifest::{
        DatasetDefinition, EnvironmentDefinition, InterpretedRunner, PrimaryTime,
        ProtocolTransport, RepositoryPath, RunOrder, WorkerDefinition,
    },
    measurements::{Measurement, MissingReason},
    planning::{
        DatasetConfigurationDefinition, LogicalCandidatePlan, LogicalExperimentPlan, LogicalPlan,
        identify_builtin_unit_dataset_definition,
    },
    records::{
        AttemptSlotRole, ContentDigest, DatasetArtifact, DatasetInstanceRecord,
        ExecutorDefinitionRecord, IdentifiedRecord, LogicalAttemptSlotRecord,
        ProblemInstanceRecord, RecordId, ResolvedAttemptSlotRecord, ResolvedEnvironmentRecord,
        ResolvedLaunchRecord, ResolvedObservationSlotRecord, ResolvedOneShotSpecificationRecord,
        ResolvedWorkerRecord, SourceBundleArtifact, SourceBundleResource, WorkerWorkingDirectory,
    },
    scheduling::{ComparisonBlock, SchedulingSlot, schedule_slots},
};
use crate::protocol::{MaterializeResponse, WorkerIdentity};
use serde_json::{Value, json};
use tempfile::{Builder, TempDir};

use crate::runtime::{
    LOCAL_TREE_HASH_VERSION,
    artifact_store::{ArtifactStore, StoredArtifact},
    dataset_materialization::{
        DatasetMaterialization, identify_dataset_derivation, materialize_dataset,
    },
    fixed_dataset_run::ExecutionTimingPolicy,
    local_tree::{file_sha256, hash_regular_tree},
    repository::CheckedRepository,
    run_store::RunStore,
    source_acquisition::HttpAcquirer,
    source_bundle::{identify_source_bundle, source_bundle_overlaps_directory},
    source_resolution::{
        SourceRequest, SourceResolutionError, resolve_source, stage_repository_sources,
    },
    worker_output::WorkerOutputValidator,
    worker_process::WorkerLogLimits,
    worker_session::PhaseTimeouts,
};

use super::RunError;

mod resume;

pub(super) struct ResolvedRun {
    pub candidates: Vec<ResolvedCandidate>,
    pub schedule: Vec<(usize, usize)>,
    pub batches: Vec<ResolvedBatch>,
    pub private_root: TempDir,
    pub resume_store: Option<RunStore>,
    pub(super) completed_profiles: super::outcomes::Selection,
}

pub(super) struct ResolvedBatch {
    pub slots: std::ops::Range<usize>,
    pub lane_count: usize,
}

pub(super) struct ResolvedCandidate {
    pub profile: Option<crate::core::profile::SelectedBufferedProfile>,
    pub streaming_profile: Option<crate::core::profile::SelectedStreamingProfile>,
    pub fresh_profile: Option<crate::core::profile::ProfilePolicy>,
    pub experiment: String,
    pub logical_selection_ids: Vec<String>,
    pub applicability: IdentifiedRecord<crate::core::applicability::ApplicabilityDecisionRecord>,
    pub dataset: Arc<DatasetSnapshot>,
    pub preparation: Option<Arc<DatasetSnapshot>>,
    pub implementation: ResolvedWorker,
    pub evaluator: ResolvedWorker,
    pub measurements: Vec<ResolvedMeasurement>,
    pub contract_id: String,
    pub problem_parameters: Value,
    pub problem_semantics: Value,
    pub implementation_parameters: Value,
    pub result_schema: PathBuf,
    pub metric_schema: PathBuf,
    pub timeouts: PhaseTimeouts,
    pub timing: ExecutionTimingPolicy,
    pub reuse_key: crate::runtime::worker_reuse::WorkerReuseKey,
}

impl ResolvedCandidate {
    pub(super) fn profile_policy(&self) -> Option<&crate::core::profile::ProfilePolicy> {
        self.profile
            .as_ref()
            .map(|p| &p.policy)
            .or_else(|| self.streaming_profile.as_ref().map(|p| &p.policy))
            .or(self.fresh_profile.as_ref())
    }
}

#[derive(Clone)]
pub(super) struct ResolvedMeasurement {
    pub fresh: Option<crate::core::profile::FreshControl>,
    additional_observations: Vec<RecordId<crate::core::records::LogicalObservationSlotRecord>>,
    pub candidate: RecordId<crate::core::records::LogicalCandidateRecord>,
    pub specification: Arc<IdentifiedRecord<ResolvedOneShotSpecificationRecord>>,
    pub selection_ids: Vec<String>,
    pub scheduling: SchedulingSlot,
    pub warmups: Arc<[IdentifiedRecord<ResolvedAttemptSlotRecord>]>,
    pub logical_slot: RecordId<LogicalAttemptSlotRecord>,
    pub attempt_slot: RecordId<ResolvedAttemptSlotRecord>,
    logical_observation: RecordId<crate::core::records::LogicalObservationSlotRecord>,
    pub seed: u64,
    pub seed_digest: ContentDigest,
    pub provenance_base: Arc<Value>,
    pub concurrency: Option<DispatchPosition>,
    pub execution_provenance: Option<CanonicalValue>,
}

#[derive(Clone, Copy)]
pub(super) struct DispatchPosition {
    pub max_concurrency: u64,
    pub batch_index: usize,
    pub batch_size: usize,
    pub lane_index: usize,
}

impl ResolvedMeasurement {
    pub(super) fn rebind(&mut self) -> Result<(), RunError> {
        self.specification = Arc::new(identify_record(self.specification.record.clone())?);
        self.attempt_slot = crate::core::identity::record_id(&self.attempt_record())?;
        for warmup in Arc::make_mut(&mut self.warmups) {
            warmup.record.specification = self.specification.id;
            *warmup = identify_record(warmup.record.clone())?;
        }
        if !self.selection_ids.is_empty() {
            self.selection_ids.extend([
                self.specification.id.to_string(),
                self.attempt_slot.to_string(),
            ]);
            self.selection_ids.extend(
                self.resolve_observations()?
                    .iter()
                    .map(|o| o.id.to_string()),
            );
        }
        Ok(())
    }

    pub fn attempt_record(&self) -> ResolvedAttemptSlotRecord {
        ResolvedAttemptSlotRecord {
            logical_slot: self.logical_slot,
            specification: self.specification.id,
        }
    }

    pub fn resolve_attempt(&self) -> IdentifiedRecord<ResolvedAttemptSlotRecord> {
        IdentifiedRecord {
            id: self.attempt_slot,
            record: self.attempt_record(),
        }
    }

    fn resolve_observation(
        &self,
        logical_slot: RecordId<crate::core::records::LogicalObservationSlotRecord>,
    ) -> Result<IdentifiedRecord<ResolvedObservationSlotRecord>, RunError> {
        Ok(identify_record(ResolvedObservationSlotRecord {
            logical_slot,
            specification: self.specification.id,
        })?)
    }

    pub fn resolve_anchor(
        &self,
    ) -> Result<IdentifiedRecord<ResolvedObservationSlotRecord>, RunError> {
        self.resolve_observation(self.logical_observation)
    }

    pub fn resolve_observations(
        &self,
    ) -> Result<Vec<IdentifiedRecord<ResolvedObservationSlotRecord>>, RunError> {
        std::iter::once(self.logical_observation)
            .chain(self.additional_observations.iter().copied())
            .map(|logical_slot| self.resolve_observation(logical_slot))
            .collect()
    }

    pub fn build_provenance(&self) -> Result<CanonicalValue, RunError> {
        let mut context = self.provenance_base.as_ref().clone();
        let block = self.scheduling.comparison_block;
        context["logical_slot_id"] = json!(self.logical_slot);
        context["implementation_seed"] = json!(self.seed);
        context["scheduling"]["comparison_block"]["implementation_repetition"] =
            json!(block.implementation_repetition);
        context["scheduling"]["comparison_block"]["measurement_index"] =
            json!(block.measurement_index);
        context["scheduling"]["slot_priority"] =
            json!(hex(self.scheduling.scheduling_priority.bytes()));
        context["resolved_specification"] = record_document(&self.specification.record)?;
        context["resolved_attempt_slot"] = record_document(&self.attempt_record())?;
        context["resolved_observation_slot"] = record_document(&self.resolve_anchor()?.record)?;
        if let Some(position) = self.concurrency {
            context["concurrency"] = json!({
                "max_concurrency": position.max_concurrency,
                "dispatch": "fixed_batches",
                "batch_index": position.batch_index,
                "batch_size": position.batch_size,
                "lane_index": position.lane_index,
            });
        }
        canonical(context)
    }

    pub fn provenance(&self) -> &CanonicalValue {
        self.execution_provenance
            .as_ref()
            .expect("dispatch builds attempt provenance")
    }
}

pub(crate) struct ResolvedWorker {
    pub launch: ResolvedLaunchRecord,
    pub identity: WorkerIdentity,
    record: ResolvedWorkerRecord,
    sources: Option<Arc<Snapshot>>,
    executable: PathBuf,
    executable_digest: String,
    provenance: Value,
}

type OriginalSource = (PathBuf, Vec<RepositoryPath>, RecordId<SourceBundleResource>);

pub(super) struct Snapshot {
    pub directory: TempDir,
    digest: ContentDigest,
    original: Option<OriginalSource>,
}

pub(super) struct DatasetSnapshot {
    manifest: Option<String>,
    pub materialization_time_ns: Measurement,
    pub artifact: StoredArtifact,
    original: Option<Arc<Snapshot>>,
}

impl DatasetSnapshot {
    fn verify(&self) -> Result<(), RunError> {
        self.artifact.verify()?;
        if let Some(original) = &self.original {
            original.verify()?;
        }
        Ok(())
    }
}

enum LaunchArgument {
    Literal(String),
    Source(PathBuf),
}

fn launch_argument(argument: &str) -> Result<LaunchArgument, RunError> {
    if let Some(relative) = argument.strip_prefix("{sources}/") {
        let path: RepositoryPath = serde_json::from_value(json!(relative)).map_err(|_| {
            unsupported("`{sources}/` arguments require a normalized repository-relative path")
        })?;
        Ok(LaunchArgument::Source(path.as_path().to_path_buf()))
    } else if argument.contains("{sources}") {
        Err(unsupported(
            "pass a source reference as a separate `{sources}/PATH` argument",
        ))
    } else {
        Ok(LaunchArgument::Literal(argument.to_owned()))
    }
}

impl Snapshot {
    pub fn verify(&self) -> Result<(), RunError> {
        if hash_regular_tree(self.directory.path())? != self.digest {
            return Err(RunError::ChangedInput);
        }
        if let Some((root, patterns, expected)) = &self.original
            && identify_source_bundle(root, patterns)? != *expected
        {
            return Err(RunError::ChangedInput);
        }
        Ok(())
    }

    fn artifact<T: CanonicalResource>(&self) -> Result<RecordId<T>, RunError> {
        Ok(identify_canonical(&canonical(json!({
            "tree_hash_version": LOCAL_TREE_HASH_VERSION,
            "tree_sha256": hex(self.digest.bytes()),
        }))?)?)
    }
}

impl ResolvedWorker {
    pub(super) fn is_container(&self) -> bool {
        matches!(
            self.provenance["environment"]["fingerprint"]["backend"].as_str(),
            Some("oci" | "apptainer")
        )
    }

    pub(crate) fn lock_record(
        &self,
        environment: &crate::core::manifest::Name,
    ) -> crate::core::lockfile::LockedWorker {
        crate::core::lockfile::LockedWorker {
            environment: environment.to_string(),
            program: self.provenance["locked_program"]["program"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| self.executable.to_string_lossy().into_owned()),
            executable_sha256: if matches!(
                self.provenance["environment"]["fingerprint"]["backend"].as_str(),
                Some("oci" | "apptainer")
            ) {
                None
            } else {
                Some(
                    self.provenance["locked_program"]["sha256"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.executable_digest.clone()),
                )
            },
            launch: self.provenance["launch"].clone(),
        }
    }

    pub fn verify(&self) -> Result<(), RunError> {
        if let Some(sources) = &self.sources {
            sources.verify()?;
        }
        if matches!(
            self.provenance["environment"]["fingerprint"]["backend"].as_str(),
            Some("oci" | "apptainer")
        ) {
            return Ok(());
        }
        if file_sha256(&self.executable)? != self.executable_digest {
            return Err(RunError::ChangedInput);
        }
        Ok(())
    }
}

impl ResolvedCandidate {
    pub(super) fn environment_class(&self) -> &str {
        self.implementation.provenance["environment"]["fingerprint"]["class"]
            .as_str()
            .expect("resolved environment class")
    }

    pub fn verify(&self) -> Result<(), RunError> {
        self.dataset.verify()?;
        if let Some(preparation) = &self.preparation {
            preparation.verify()?;
        }
        self.implementation.verify()?;
        self.evaluator.verify()
    }

    pub fn validate_destination(&self, output: &Path) -> Result<(), RunError> {
        for snapshot in self
            .dataset
            .original
            .iter()
            .chain(self.implementation.sources.iter())
            .chain(self.evaluator.sources.iter())
        {
            validate_snapshot_destination(snapshot, output)?;
        }
        Ok(())
    }
}

fn validate_snapshot_destination(snapshot: &Snapshot, output: &Path) -> Result<(), RunError> {
    if let Some((root, patterns, _)) = &snapshot.original
        && source_bundle_overlaps_directory(root, patterns, output)?
    {
        return Err(unsupported(
            "choose an output directory outside selected source directories and possible glob matches",
        ));
    }
    Ok(())
}

pub(super) struct SlotSelection<'a> {
    pub reuse_committed_inputs: bool,
    pub explicit_ids: bool,
    pub selected_ids: &'a [String],
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve(
    repository: &CheckedRepository,
    plan: &LogicalPlan,
    output: &Path,
    cache_directory: Option<&Path>,
    runtime: &crate::protocol::RuntimeSettings,
    locked: Option<&crate::runtime::lockfile::VerifiedLock>,
    selection: SlotSelection<'_>,
    progress: &mut impl FnMut(&super::RunProgress) -> io::Result<()>,
) -> Result<ResolvedRun, RunError> {
    for experiment in &plan.experiments {
        let policy = &experiment.execution_policy.record;
        if policy.max_concurrency == 0
            || policy.max_concurrency > crate::core::canonical::MAX_SAFE_INTEGER
        {
            return Err(unsupported(
                "max_concurrency must be a positive safe integer",
            ));
        }
        if policy.primary_time == PrimaryTime::CpuTime {
            return Err(unsupported(format!(
                "execution policy `{}` requires timing outside the trusted local path; use wall or implementation timing",
                policy.name,
            )));
        }
        scientific_timeout(policy.timeout.as_deref())?;
    }
    if plan
        .experiments
        .iter()
        .all(|experiment| experiment.candidates.is_empty())
    {
        return Err(unsupported(
            "`run` requires at least one measured attempt slot",
        ));
    }

    let mut logical_slots = BTreeSet::new();
    for experiment in &plan.experiments {
        for candidate in &experiment.candidates {
            for specification in &candidate.specifications {
                for slot in &specification.attempt_slots {
                    if !logical_slots.insert(slot.id) {
                        return Err(unsupported(
                            "the plan selects a resolved attempt slot more than once; use distinct experiment seeds for independent executions",
                        ));
                    }
                }
            }
        }
    }
    drop(logical_slots);
    let timeouts = resolve_worker_timeouts(repository)?;
    let private_root = Builder::new().prefix("metewand-run-").tempdir()?;
    let executor = identify_record(ExecutorDefinitionRecord {
        kind: serde_json::from_value(json!("trusted_local")).expect("static valid name"),
        configuration: canonical({
            let mut configuration = executor_configuration();
            if timeouts != PhaseTimeouts::default() {
                configuration["worker_timeouts_ns"] = timeouts.provenance();
            }
            if locked.is_some() {
                configuration["environment_class"] = json!("locked");
            }
            configuration
        })?,
    })?;
    progress(&super::RunProgress::Preparing(super::PreparationProgress {
        phase: super::PreparationPhase::ResolvingWorkers,
        component: repository.manifest.name.to_string(),
    }))?;
    // Resolve every launch and fixed dataset before any acquisition or worker runs.
    let mut prepared = Vec::new();
    let mut worker_sources = WorkerSources::default();
    let mut dataset_plans = BTreeMap::new();
    for experiment in &plan.experiments {
        for candidate in &experiment.candidates {
            if crate::runtime::run_stop::requested() {
                return Err(RunError::Interrupted);
            }
            let implementation_name = repository
                .planning_catalog
                .implementation_definitions
                .iter()
                .find(|(_, id)| **id == candidate.implementation_configuration.record.definition)
                .expect("checked implementation")
                .0;
            let problem_name = repository
                .planning_catalog
                .problem_definitions
                .iter()
                .find(|(_, id)| **id == candidate.problem_configuration.record.definition)
                .expect("checked problem")
                .0;
            let implementation = resolve_worker_with_sources(
                repository,
                &repository.manifest.implementations[implementation_name].worker,
                private_root.path(),
                locked,
                &mut worker_sources,
            )?;
            let evaluator = resolve_worker_with_sources(
                repository,
                &repository.manifest.problems[problem_name].evaluator,
                private_root.path(),
                locked,
                &mut worker_sources,
            )?;
            let executor = if matches!(
                implementation.provenance["environment"]["fingerprint"]["backend"].as_str(),
                Some("oci" | "apptainer")
            ) || matches!(
                evaluator.provenance["environment"]["fingerprint"]["backend"].as_str(),
                Some("oci" | "apptainer")
            ) {
                identify_record(ExecutorDefinitionRecord {
                    kind: serde_json::from_value(json!(
                        if implementation.provenance["environment"]["fingerprint"]["backend"]
                            == "apptainer"
                            || evaluator.provenance["environment"]["fingerprint"]["backend"]
                                == "apptainer"
                        {
                            "container_local"
                        } else {
                            "docker_local"
                        }
                    ))
                    .expect("valid name"),
                    configuration: canonical(
                        json!({"base":executor.record.configuration.as_json(),"implementation":implementation.provenance["environment"]["fingerprint"]["backend"],"evaluator":evaluator.provenance["environment"]["fingerprint"]["backend"],"network":"host","transport":"socket","accounting":"unsupported"}),
                    )?,
                })?
            } else {
                executor.clone()
            };
            let dataset = match dataset_plans
                .entry(candidate.dataset_configuration.record.definition)
            {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(prepare_dataset(
                    repository,
                    candidate,
                    private_root.path(),
                    locked,
                    &mut worker_sources,
                )?),
            }
            .clone();
            let preparation = repository.manifest.problems[problem_name]
                .preparation
                .as_ref()
                .map(|definition| {
                    Ok::<_, RunError>((
                        definition,
                        resolve_worker_with_sources(
                            repository,
                            &definition.worker,
                            private_root.path(),
                            locked,
                            &mut worker_sources,
                        )?,
                    ))
                })
                .transpose()?;
            for sources in implementation
                .sources
                .iter()
                .chain(evaluator.sources.iter())
                .chain(
                    preparation
                        .iter()
                        .flat_map(|(_, worker)| worker.sources.iter()),
                )
            {
                validate_snapshot_destination(sources, output)?;
            }
            match &dataset {
                DatasetPlan::Ready(snapshot, _) => validate_snapshot_destination(snapshot, output)?,
                DatasetPlan::Generated(_, materializer) => {
                    if !runtime.is_empty() && materializer.is_container() {
                        return Err(unsupported(
                            "named host download caches require a local dataset materializer; container cache mounts are not supported",
                        ));
                    }
                    if let Some(sources) = &materializer.sources {
                        validate_snapshot_destination(sources, output)?;
                    }
                }
            }

            prepared.push((
                candidate,
                experiment,
                implementation,
                evaluator,
                dataset,
                preparation,
                executor,
            ));
        }
    }
    let temporary_cache = private_root.path().join("artifacts");
    let cache_directory = cache_directory.unwrap_or(&temporary_cache);
    for directory in runtime.caches().values().map(Path::new) {
        if directory.starts_with(output)
            || output.starts_with(directory)
            || directory.starts_with(cache_directory)
            || cache_directory.starts_with(directory)
        {
            return Err(unsupported(
                "download caches, artifact cache, and run output must be separate directories",
            ));
        }
    }
    if cache_directory.starts_with(output) || output.starts_with(cache_directory) {
        return Err(unsupported(
            "artifact cache and run output must be separate directories",
        ));
    }
    for (_, _, implementation, evaluator, dataset, preparation, _) in &prepared {
        for snapshot in implementation
            .sources
            .iter()
            .chain(evaluator.sources.iter())
            .chain(
                preparation
                    .iter()
                    .flat_map(|(_, worker)| worker.sources.iter()),
            )
        {
            validate_snapshot_destination(snapshot, cache_directory)?;
        }
        match dataset {
            DatasetPlan::Ready(snapshot, _) => {
                validate_snapshot_destination(snapshot, cache_directory)?
            }
            DatasetPlan::Generated(_, materializer) => {
                if let Some(snapshot) = &materializer.sources {
                    validate_snapshot_destination(snapshot, cache_directory)?;
                }
            }
        }
    }
    let resume_store = selection
        .reuse_committed_inputs
        .then(|| RunStore::open(output))
        .transpose()?;
    if let Some(store) = &resume_store {
        let mut committed = resume::CommittedInputs::default();
        let mut all_accepted = true;
        for (candidate, experiment, implementation, evaluator, dataset, preparation, executor) in
            &prepared
        {
            let adaptive = repository.manifest.observation_policies
                [&experiment.observation_policy.record.name]
                .profile
                .as_ref()
                .is_some_and(|profile| profile.policy.adaptive_budget.is_some());
            if adaptive
                || candidate
                    .implementation_capabilities
                    .iter()
                    .any(|capability| {
                        capability.capability
                            == crate::core::manifest::ImplementationCapability::Applicability
                    })
                || !committed.accepted(
                    repository,
                    store,
                    candidate,
                    implementation,
                    evaluator,
                    dataset,
                    preparation.as_ref().map(|(_, worker)| worker),
                    executor.id,
                    experiment,
                    selection.selected_ids,
                )?
            {
                all_accepted = false;
                break;
            }
        }
        if all_accepted
            && committed.paired_complete(output, repository.manifest.name.as_str(), store)?
        {
            if locked.is_none() {
                progress(&super::RunProgress::ReusedMeasurementsWithUnverifiedDependencies)?;
            }
            return Ok(ResolvedRun {
                candidates: Vec::new(),
                schedule: Vec::new(),
                batches: Vec::new(),
                completed_profiles: committed.profiles,
                private_root,
                resume_store,
            });
        }
    }
    let store = ArtifactStore::open(cache_directory)?;
    let mut datasets = BTreeMap::new();
    let mut preparations = BTreeMap::new();
    let mut candidates = Vec::new();
    for (candidate, experiment, implementation, evaluator, dataset_plan, preparation, executor) in
        prepared
    {
        if crate::runtime::run_stop::requested() {
            return Err(RunError::Interrupted);
        }
        let key = candidate.dataset_configuration.id;
        if let std::collections::btree_map::Entry::Vacant(entry) = datasets.entry(key) {
            let name = repository
                .planning_catalog
                .dataset_definitions
                .iter()
                .find(|(_, id)| **id == candidate.dataset_configuration.record.definition)
                .expect("checked dataset")
                .0
                .to_string();
            progress(&super::RunProgress::Preparing(super::PreparationProgress {
                phase: super::PreparationPhase::PreparingDataset,
                component: name,
            }))?;
            let (snapshot, output_schema, provenance) = match dataset_plan {
                DatasetPlan::Ready(snapshot, schema) => {
                    snapshot.verify()?;
                    let artifact = match store.get(snapshot.digest)? {
                        Some(artifact) => artifact,
                        None => store.import_tree(snapshot.directory.path(), snapshot.digest)?,
                    };
                    (
                        Arc::new(DatasetSnapshot {
                            materialization_time_ns: Measurement::unavailable(
                                MissingReason::ProvidedDataset,
                            ),
                            manifest: snapshot
                                .directory
                                .path()
                                .join("dataset-manifest.json")
                                .exists()
                                .then(|| "dataset-manifest.json".into()),
                            artifact,
                            original: Some(snapshot),
                        }),
                        schema,
                        None,
                    )
                }
                DatasetPlan::Generated(definition, materializer) => {
                    materializer.verify()?;
                    let source = definition
                        .source
                        .as_ref()
                        .map(|source| {
                            let backend =
                                HttpAcquirer::new(timeouts.materialize, 1024 * 1024 * 1024)?;
                            resolve_source(
                                &SourceRequest::PinnedUrl(source),
                                Some(&backend),
                                private_root.path(),
                            )
                        })
                        .transpose()?;
                    let derivation = identify_dataset_derivation(
                        &candidate.dataset_configuration.record,
                        source.as_ref(),
                        &materializer.record,
                    )?;
                    let (artifact, provenance, materialization_time_ns, manifest) =
                        if let Some(cached) = store.lookup_dataset(&derivation)? {
                            WorkerOutputValidator::new(&repository.schemas)?
                                .validate_materialized_dataset(
                                    cached.artifact.directory(),
                                    &MaterializeResponse::new(
                                        "cache".parse().expect("static request ID"),
                                        cached.manifest.as_path().to_str().expect("UTF-8 manifest"),
                                    ),
                                    definition.output_schema.as_path(),
                                )?;
                            (
                                cached.artifact,
                                cached.provenance,
                                Measurement::unavailable(MissingReason::CacheHit),
                                cached.manifest.as_path().to_string_lossy().into_owned(),
                            )
                        } else {
                            let materialized = materialize_dataset(DatasetMaterialization {
                                runtime,
                                configuration: &candidate.dataset_configuration.record,
                                source: source.as_ref(),
                                launch: &materializer.launch,
                                worker: &materializer.record,
                                output_schema: definition.output_schema.as_path(),
                                schemas: &repository.schemas,
                                validator: None,
                                private_root: private_root.path(),
                                timeouts,
                                log_limits: WorkerLogLimits::new(64 * 1024, 64 * 1024),
                            })?;
                            let artifact = store.publish_dataset(&materialized)?;
                            (
                                artifact,
                                materialized.provenance.clone(),
                                materialized.materialization_time_ns,
                                materialized
                                    .manifest
                                    .manifest_path()
                                    .to_string_lossy()
                                    .into_owned(),
                            )
                        };
                    materializer.verify()?;
                    (
                        Arc::new(DatasetSnapshot {
                            materialization_time_ns,
                            manifest: Some(manifest),
                            artifact,
                            original: None,
                        }),
                        repository.resources.schemas[definition.output_schema.as_path()],
                        Some(provenance),
                    )
                }
            };
            entry.insert(ResolvedDataset {
                snapshot,
                output_schema,
                provenance,
            });
        }
        let preparation_key = (key, candidate.problem_configuration.id);
        if let Some((definition, worker)) = preparation
            && let std::collections::btree_map::Entry::Vacant(entry) =
                preparations.entry(preparation_key)
        {
            progress(&super::RunProgress::Preparing(super::PreparationProgress {
                phase: super::PreparationPhase::PreparingProblem,
                component: experiment.name.to_string(),
            }))?;
            let dataset = &datasets[&key];
            entry.insert(resolve_preparation(
                repository,
                candidate,
                dataset,
                definition,
                &worker,
                &store,
                private_root.path(),
                timeouts,
            )?);
        }
        if candidate
            .implementation_capabilities
            .iter()
            .any(|capability| {
                capability.capability
                    == crate::core::manifest::ImplementationCapability::Applicability
            })
        {
            let implementation = repository
                .planning_catalog
                .implementation_definitions
                .iter()
                .find(|(_, id)| **id == candidate.implementation_configuration.record.definition)
                .expect("checked implementation")
                .0;
            progress(&super::RunProgress::Preparing(super::PreparationProgress {
                phase: super::PreparationPhase::CheckingApplicability,
                component: format!("{} / {implementation}", experiment.name),
            }))?;
        }
        candidates.push(resolve_candidate(
            repository,
            candidate,
            experiment,
            executor.id,
            implementation,
            evaluator,
            &datasets[&key],
            preparations.get(&preparation_key),
            selection.explicit_ids,
        )?);
    }
    let mut invocation_provenance = json!({
        "runner": crate::runtime::build_evidence::executable_evidence(&env::current_exe()?)?,
        "host_observation": crate::runtime::build_evidence::host_observation(),
        "repository": crate::runtime::build_evidence::repository_observation(&repository.root),
    });
    if !runtime.is_empty() {
        invocation_provenance["runtime"] = json!(runtime);
    }
    let invocation_provenance = invocation_provenance
        .as_object()
        .expect("invocation object");
    let mut slots = BTreeSet::new();
    for candidate in &mut candidates {
        if let Some(first) = candidate.measurements.first() {
            let mut context = first.provenance_base.as_ref().clone();
            context
                .as_object_mut()
                .expect("candidate context")
                .extend(invocation_provenance.clone());
            let context = Arc::new(context);
            for measurement in &mut candidate.measurements {
                measurement.provenance_base = Arc::clone(&context);
            }
        }
        for measurement in &candidate.measurements {
            if !slots.insert(measurement.attempt_slot) {
                return Err(unsupported(
                    "the plan selects a resolved attempt slot more than once; use distinct experiment seeds for independent executions",
                ));
            }
        }
    }
    drop(slots);
    let mut schedule = Vec::new();
    let mut candidate_offset = 0;
    for experiment in &plan.experiments {
        let mut positions = Vec::new();
        let mut scheduling_slots = Vec::new();
        for (candidate_index, candidate) in candidates
            .iter()
            .enumerate()
            .skip(candidate_offset)
            .take(experiment.candidates.len())
        {
            for (measurement_index, measurement) in candidate.measurements.iter().enumerate() {
                positions.push((candidate_index, measurement_index));
                scheduling_slots.push(measurement.scheduling);
            }
        }
        let ordered = schedule_slots(
            experiment.execution_policy.record.run_order,
            &scheduling_slots,
        )
        .into_iter()
        .map(|index| positions[index])
        .collect::<Vec<_>>();
        if !ordered.is_empty() {
            let max_concurrency = experiment.execution_policy.record.max_concurrency;
            let dataset_groups = ordered
                .chunk_by(|&(a, m), &(b, n)| {
                    candidates[a].measurements[m]
                        .scheduling
                        .comparison_block
                        .dataset_instance
                        == candidates[b].measurements[n]
                            .scheduling
                            .comparison_block
                            .dataset_instance
                })
                .map(|group| group.len())
                .collect::<Vec<_>>();
            let mut offset = 0;
            let mut batch_index = 0;
            for group_size in dataset_groups {
                // Finish each dataset before dispatching another, including partial batches.
                let lane_count = max_concurrency.min(group_size as u64) as usize;
                let group = &ordered[offset..offset + group_size];
                for batch in group.chunks(lane_count) {
                    for (lane_index, &(candidate, measurement)) in batch.iter().enumerate() {
                        candidates[candidate].measurements[measurement].concurrency =
                            Some(DispatchPosition {
                                max_concurrency,
                                batch_index,
                                batch_size: batch.len(),
                                lane_index,
                            });
                    }
                    offset += batch.len();
                    batch_index += 1;
                }
            }
        }
        schedule.extend(ordered);
        candidate_offset += experiment.candidates.len();
    }
    Ok(ResolvedRun {
        candidates,
        schedule,
        batches: Vec::new(),
        completed_profiles: Default::default(),
        private_root,
        resume_store,
    })
}

#[derive(Clone)]
enum DatasetPlan<'a> {
    Ready(
        Arc<Snapshot>,
        RecordId<crate::core::records::SchemaResource>,
    ),
    Generated(
        &'a crate::core::manifest::GeneratedDatasetDefinition,
        Arc<ResolvedWorker>,
    ),
}

fn prepare_dataset<'a>(
    repository: &'a CheckedRepository,
    candidate: &LogicalCandidatePlan,
    private_root: &Path,
    locked: Option<&crate::runtime::lockfile::VerifiedLock>,
    worker_sources: &mut WorkerSources,
) -> Result<DatasetPlan<'a>, RunError> {
    let catalog = &repository.planning_catalog;
    let dataset_definition = catalog
        .dataset_definitions
        .iter()
        .find(|(_, id)| **id == candidate.dataset_configuration.record.definition)
        .expect("checked plan dataset definition")
        .0;
    match dataset_definition {
        DatasetConfigurationDefinition::Unit => {
            let directory = Builder::new().prefix("unit-").tempdir_in(private_root)?;
            let digest = hash_regular_tree(directory.path())?;
            Ok(DatasetPlan::Ready(
                Arc::new(Snapshot {
                    directory,
                    digest,
                    original: None,
                }),
                identify_builtin_unit_dataset_definition()?
                    .record
                    .output_schema,
            ))
        }
        DatasetConfigurationDefinition::Named(name) => {
            let definition = match &repository.manifest.datasets[name] {
                DatasetDefinition::Fixed(definition) => definition,
                DatasetDefinition::Generated(definition) => {
                    if let Some(source) = &definition.source {
                        let url = reqwest::Url::parse(&source.url)
                            .map_err(|_| unsupported("invalid materializer source URL"))?;
                        if !matches!(url.scheme(), "http" | "https")
                            || !url.username().is_empty()
                            || url.password().is_some()
                        {
                            return Err(unsupported(
                                "materializer URLs require HTTP(S) without credentials",
                            ));
                        }
                    }
                    let worker = resolve_worker_with_sources(
                        repository,
                        &definition.worker,
                        private_root,
                        locked,
                        worker_sources,
                    )?;
                    return Ok(DatasetPlan::Generated(definition, Arc::new(worker)));
                }
            };
            let (directory, original) =
                stage_snapshot(repository, &definition.sources, private_root)?;
            let manifest_path = directory.path().join("dataset-manifest.json");
            if manifest_path.exists() {
                return Err(unsupported(
                    "fixed data reserves `dataset-manifest.json` for its generated inventory",
                ));
            }
            let files = file_inventory(directory.path())?;
            fs::write(
                &manifest_path,
                canonical(json!({"schema_version": 1, "complete": true, "files": files}))?
                    .to_canonical_bytes()?,
            )?;
            WorkerOutputValidator::new(&repository.schemas)?.validate_materialized_dataset(
                directory.path(),
                &MaterializeResponse::new(
                    "fixed".parse().expect("static request ID"),
                    "dataset-manifest.json",
                ),
                definition.output_schema.as_path(),
            )?;
            let digest = hash_regular_tree(directory.path())?;
            Ok(DatasetPlan::Ready(
                Arc::new(Snapshot {
                    directory,
                    digest,
                    original: Some(original),
                }),
                repository.resources.schemas[definition.output_schema.as_path()],
            ))
        }
    }
}

struct ResolvedDataset {
    snapshot: Arc<DatasetSnapshot>,
    output_schema: RecordId<crate::core::records::SchemaResource>,
    provenance: Option<CanonicalValue>,
}

struct ResolvedPreparation {
    snapshot: Arc<DatasetSnapshot>,
    provenance: CanonicalValue,
}

fn artifact_id(artifact: &StoredArtifact) -> Result<RecordId<DatasetArtifact>, RunError> {
    Ok(identify_canonical(&canonical(json!({
        "tree_hash_version": LOCAL_TREE_HASH_VERSION,
        "tree_sha256": hex(artifact.digest().bytes()),
    }))?)?)
}

#[allow(clippy::too_many_arguments)]
fn resolve_preparation(
    repository: &CheckedRepository,
    candidate: &LogicalCandidatePlan,
    dataset: &ResolvedDataset,
    definition: &crate::core::manifest::ProblemPreparationDefinition,
    worker: &ResolvedWorker,
    store: &ArtifactStore,
    private_root: &Path,
    timeouts: PhaseTimeouts,
) -> Result<ResolvedPreparation, RunError> {
    use crate::core::materialization::ProblemPreparationRecord;
    use crate::runtime::dataset_materialization::{ProblemPreparation, prepare_problem};
    let dataset_instance = identify_record(DatasetInstanceRecord {
        configuration: candidate.dataset_configuration.id,
        artifact: artifact_id(&dataset.snapshot.artifact)?,
        output_schema: dataset.output_schema,
    })?;
    let derivation = identify_record(ProblemPreparationRecord {
        dataset: dataset_instance.id,
        problem: candidate.problem_configuration.id,
        preparer: worker.record.clone(),
    })?;
    let problem = repository
        .planning_catalog
        .problem_definitions
        .iter()
        .find(|(_, id)| **id == candidate.problem_configuration.record.definition)
        .expect("checked problem")
        .0;
    worker.verify()?;
    dataset.snapshot.verify()?;
    let (artifact, provenance, materialization_time_ns, manifest) =
        if let Some(cached) = store.lookup_dataset(&derivation)? {
            WorkerOutputValidator::new(&repository.schemas)?.validate_materialized_dataset(
                cached.artifact.directory(),
                &MaterializeResponse::new(
                    "cache".parse().expect("static request ID"),
                    cached.manifest.as_str(),
                ),
                definition.output_schema.as_path(),
            )?;
            (
                cached.artifact,
                cached.provenance,
                Measurement::unavailable(MissingReason::CacheHit),
                cached.manifest.as_str().to_owned(),
            )
        } else {
            let materialized = prepare_problem(ProblemPreparation {
                derivation,
                dataset: &dataset.snapshot.artifact,
                contract: repository.resources.problem_contracts[problem].to_string(),
                parameters: &candidate.problem_configuration.record.parameters,
                launch: &worker.launch,
                output_schema: definition.output_schema.as_path(),
                schemas: &repository.schemas,
                private_root,
                timeouts,
            })?;
            let artifact = store.publish_dataset(&materialized)?;
            (
                artifact,
                materialized.provenance,
                materialized.materialization_time_ns,
                materialized
                    .manifest
                    .manifest_path()
                    .to_string_lossy()
                    .into_owned(),
            )
        };
    worker.verify()?;
    dataset.snapshot.verify()?;
    Ok(ResolvedPreparation {
        snapshot: Arc::new(DatasetSnapshot {
            manifest: Some(manifest),
            materialization_time_ns,
            artifact,
            original: None,
        }),
        provenance,
    })
}

fn resolved_specification(
    logical_specification: RecordId<crate::core::records::OneShotLogicalSpecificationRecord>,
    problem_instance: RecordId<ProblemInstanceRecord>,
    implementation: ResolvedWorkerRecord,
    evaluator: ResolvedWorkerRecord,
    executor: RecordId<ExecutorDefinitionRecord>,
    applicability: Option<RecordId<crate::core::applicability::ApplicabilityDecisionRecord>>,
    adaptive_measurements: Option<crate::core::manifest::AdaptiveMeasurementRepetitions>,
) -> Result<IdentifiedRecord<ResolvedOneShotSpecificationRecord>, RunError> {
    Ok(identify_record(ResolvedOneShotSpecificationRecord {
        adaptive_measurements,
        adaptive_budget_group: None,
        paired_measurement_group: None,
        calibration: None,
        applicability,
        logical_specification,
        problem_instance,
        implementation,
        evaluator,
        executor,
        wire_protocol_version: crate::protocol::WIRE_PROTOCOL_VERSION,
        execution_semantics_version: EXECUTION_SEMANTICS_VERSION,
    })?)
}

#[allow(clippy::too_many_arguments)]
fn resolve_candidate(
    repository: &CheckedRepository,
    candidate: &LogicalCandidatePlan,
    experiment: &LogicalExperimentPlan,
    executor: RecordId<ExecutorDefinitionRecord>,
    implementation: ResolvedWorker,
    evaluator: ResolvedWorker,
    dataset: &ResolvedDataset,
    preparation: Option<&ResolvedPreparation>,
    explicit_ids: bool,
) -> Result<ResolvedCandidate, RunError> {
    let policy = experiment.execution_policy.record.clone();
    let timing = ExecutionTimingPolicy {
        scope: policy.timing_scope,
        timeout: scientific_timeout(policy.timeout.as_deref())?,
    };
    let output_schema = dataset.output_schema;
    let dataset_provenance = dataset.provenance.as_ref();
    let dataset = Arc::clone(&dataset.snapshot);
    let catalog = &repository.planning_catalog;
    let dataset_instance = identify_record(DatasetInstanceRecord {
        configuration: candidate.dataset_configuration.id,
        artifact: artifact_id(&dataset.artifact)?,
        output_schema,
    })?;
    let problem_instance = identify_record(ProblemInstanceRecord {
        dataset: dataset_instance.id,
        configuration: candidate.problem_configuration.id,
        preparation: preparation
            .map(|p| artifact_id(&p.snapshot.artifact))
            .transpose()?,
    })?;
    let problem_name = catalog
        .problem_definitions
        .iter()
        .find(|(_, id)| **id == candidate.problem_configuration.record.definition)
        .expect("checked plan problem definition")
        .0;
    let contract = &repository.problem_contracts[problem_name];
    let implementation_name = catalog
        .implementation_definitions
        .iter()
        .find(|(_, id)| **id == candidate.implementation_configuration.record.definition)
        .expect("checked implementation definition")
        .0;
    let dataset_name = catalog
        .dataset_definitions
        .iter()
        .find(|(_, id)| **id == candidate.dataset_configuration.record.definition)
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| "unit".to_owned());
    let comparison = json!({"experiment": experiment.name.as_str(), "dataset": dataset_name,
        "problem": problem_name.as_str(), "implementation": implementation_name.as_str(),
        "case": match &candidate.source { crate::core::planning::ConfigurationSource::Case(name) => Some(name.as_str()), _ => None },
        "parameters": {"dataset": candidate.dataset_configuration.record.parameters.as_json(),
            "problem": candidate.problem_configuration.record.parameters.as_json(),
            "implementation": candidate.implementation_configuration.record.parameters.as_json()}});
    let declaration = repository
        .manifest
        .experiments
        .iter()
        .find(|e| e.name == experiment.name)
        .expect("planned experiment declaration");
    let analysis_settings = json!({
        "benchmark": repository.manifest.name.as_str(),
        "implementation_repetitions": declaration.implementation_repetitions,
        "measurement_repetitions": declaration.measurement_repetitions.maximum(),
        "observation_policy": record_document(candidate.profile_policy.as_ref()
            .map_or(&experiment.observation_policy.record, |p| &p.record))?,
    });

    let adaptive_measurements = candidate.candidate.record.adaptive_measurements;
    let definition = repository.manifest.observation_policies
        [&experiment.observation_policy.record.name]
        .profile
        .as_ref();
    let binding = definition.map(|p| {
        let name = catalog
            .implementation_definitions
            .iter()
            .find(|(_, id)| **id == candidate.implementation_configuration.record.definition)
            .expect("checked implementation")
            .0;
        (&p.policy, &p.implementations[name])
    });
    let profile = binding.and_then(|(policy, binding)| match binding {
        crate::core::profile::ProfileBinding::Buffered(binding) => {
            Some(crate::core::profile::SelectedBufferedProfile {
                policy: policy.clone(),
                instrumented_scope: binding.instrumented_scope.clone(),
                scope: contract.instrumented_scopes[&binding.instrumented_scope].clone(),
                instrumentation: binding.instrumentation.clone(),
                check_schedule: binding.check_schedule.clone(),
            })
        }
        _ => None,
    });
    let streaming_profile = binding.and_then(|(policy, binding)| match binding {
        crate::core::profile::ProfileBinding::Streaming(binding) => {
            Some(crate::core::profile::SelectedStreamingProfile {
                policy: policy.clone(),
                check_schedule: binding.check_schedule.clone(),
            })
        }
        _ => None,
    });
    let fresh_profile = binding.and_then(|(policy, binding)| {
        matches!(binding, crate::core::profile::ProfileBinding::Fresh(_)).then(|| policy.clone())
    });
    let applicability = resolve_applicability(
        candidate,
        &implementation,
        &dataset,
        dataset_instance.id,
        repository.resources.problem_contracts[problem_name].to_string(),
        &policy,
        repository.manifest.worker_timeouts.into(),
        preparation,
    )?;
    let mut provenance = json!({
            "comparison": comparison,
            "analysis": analysis_settings,
            "applicability": applicability.record,
            "controls": crate::core::controls::local_control_report(&policy),
            "execution_policy": record_document(&policy)?,
            "manifest_hash": repository.manifest_hash.to_string(),
            "timing_scope": timing.scope.to_string(),
            "operation_scope": timing.scope == crate::core::manifest::TimingScope::ExecuteOnly,
            "scientific_timeout_ns": timing.timeout.map(|limit| limit.as_nanos().to_string()),
            "operational_timeouts_ns": PhaseTimeouts::from(repository.manifest.worker_timeouts).provenance(),
            "logical_candidate_id": candidate.candidate.id,
            "scheduling": {
                "run_order": match policy.run_order {
                    RunOrder::Sequential => "sequential",
                    RunOrder::Randomized => "randomized",
                },
                "policy_version": SCHEDULING_POLICY_VERSION,
                "seed": experiment.scheduling_seed.value,
                "seed_digest": hex(experiment.scheduling_seed.derivation_digest.bytes()),
                "comparison_block": {
                    "dataset_instance": dataset_instance.id,
                    "problem_configuration": candidate.problem_configuration.id,
                },
            },
            "dataset_materialization": dataset_provenance.map(CanonicalValue::as_json),
            "dataset_immutability": {
                "view": "copy", "enforcement": "best_effort",
                "verification": "each_worker_operation",
            },
            "dataset_instance": record_document(&dataset_instance.record)?,
            "problem_instance": record_document(&problem_instance.record)?,
            "implementation": implementation.provenance,
            "evaluator": evaluator.provenance,
            "repository_commit": null, "dirty_tree_hash": null, "build_fingerprint": null,
            "cpu_model": null, "selected_cores": null, "memory": null, "kernel": null,
            "language_runtime": null, "blas": null, "thread_settings": null,
    });
    if let Some(preparation) = preparation {
        provenance["problem_preparation"] = preparation.provenance.as_json().clone();
        provenance["problem_preparation_time_ns"] =
            json!(preparation.snapshot.materialization_time_ns);
    }
    if let Some(streaming) = &streaming_profile {
        provenance["streaming_profile"] = json!(streaming);
    }
    let provenance_base = Arc::new(provenance);
    let observation_bound = profile
        .as_ref()
        .map(|p| p.policy.max_observations)
        .or_else(|| {
            streaming_profile
                .as_ref()
                .map(|p| p.policy.max_observations)
        })
        .unwrap_or(1);
    let mut measurements = Vec::new();
    for specification in candidate.specifications.iter().filter(|_| {
        applicability.record.outcome
            != crate::core::applicability::ApplicabilityOutcome::NotApplicable
    }) {
        let resolved = resolved_specification(
            specification.specification.id,
            problem_instance.id,
            implementation.record.clone(),
            evaluator.record.clone(),
            executor,
            applicability
                .record
                .checked_inputs
                .as_ref()
                .map(|_| applicability.id),
            adaptive_measurements,
        )?;
        let warmups = specification
            .attempt_slots
            .iter()
            .filter_map(|slot| {
                if matches!(slot.record.role, AttemptSlotRole::Warmup { .. }) {
                    Some(identify_record(ResolvedAttemptSlotRecord {
                        logical_slot: slot.id,
                        specification: resolved.id,
                    }))
                } else {
                    None
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let resolved = Arc::new(resolved);
        let warmups: Arc<[_]> = Arc::from(warmups);
        let observations_by_id = specification.observations_by_id();
        let observations_by_index = if fresh_profile.is_none() && observation_bound > 1 {
            specification
                .observation_slots
                .iter()
                .map(|observation| (observation.record.measurement_index, observation))
                .collect::<BTreeMap<_, _>>()
        } else {
            BTreeMap::new()
        };
        for slot in specification
            .attempt_slots
            .iter()
            .filter(|slot| matches!(slot.record.role, AttemptSlotRole::Measured { .. }))
        {
            let AttemptSlotRole::Measured { observation_slot } = slot.record.role else {
                unreachable!("only measured slots were selected");
            };
            let logical_observation = observations_by_id[&observation_slot];
            let scheduling = SchedulingSlot {
                observation_round: logical_observation
                    .record
                    .fresh
                    .as_ref()
                    .map_or(0, |f| f.schedule_index),
                logical_slot: slot.id,
                comparison_block: ComparisonBlock {
                    dataset_instance: dataset_instance.id,
                    problem_configuration: candidate.problem_configuration.id,
                    implementation_repetition: specification
                        .specification
                        .record
                        .implementation_repetition,
                    measurement_index: streaming_profile.as_ref().map_or(
                        logical_observation.record.measurement_index,
                        |profile| {
                            profile.measurement_index(logical_observation.record.measurement_index)
                        },
                    ),
                },
                scheduling_priority: slot.record.scheduling_priority,
            };
            let attempt_slot = crate::core::identity::record_id(&ResolvedAttemptSlotRecord {
                logical_slot: slot.id,
                specification: resolved.id,
            })?;
            let additional_observations = if observations_by_index.is_empty() {
                Vec::new()
            } else {
                let start = logical_observation.record.measurement_index;
                observations_by_index
                    .range(start..start.saturating_add(observation_bound))
                    .map(|(_, observation)| observation.id)
                    .filter(|id| *id != observation_slot)
                    .collect()
            };
            let mut measurement = ResolvedMeasurement {
                fresh: logical_observation.record.fresh.clone(),
                additional_observations,
                candidate: candidate.candidate.id,
                specification: resolved.clone(),
                selection_ids: Vec::new(),
                scheduling,
                warmups: warmups.clone(),
                logical_slot: slot.id,
                attempt_slot,
                logical_observation: observation_slot,
                seed: specification.specification.record.implementation_seed.value,
                seed_digest: specification
                    .specification
                    .record
                    .implementation_seed
                    .derivation_digest,
                provenance_base: Arc::clone(&provenance_base),
                concurrency: None,
                execution_provenance: None,
            };
            if explicit_ids {
                measurement.selection_ids = vec![
                    candidate.candidate.id.to_string(),
                    specification.specification.id.to_string(),
                    resolved.id.to_string(),
                    slot.id.to_string(),
                    measurement.attempt_slot.to_string(),
                    if applicability.record.checked_inputs.is_some() {
                        applicability.id.to_string()
                    } else {
                        format!("run-store-v1:unconditional:{}", candidate.candidate.id)
                    },
                ];
                for observation in measurement.resolve_observations()? {
                    measurement.selection_ids.push(observation.id.to_string());
                    measurement
                        .selection_ids
                        .push(observation.record.logical_slot.to_string());
                }
            }
            measurements.push(measurement);
        }
    }
    let reuse_key = crate::runtime::worker_reuse::WorkerReuseKey {
        selected_capabilities: vec![if fresh_profile.is_some() {
            crate::protocol::Capability::FreshSequence
        } else if streaming_profile.is_some() {
            crate::protocol::Capability::StreamingProfile
        } else if profile.is_some() {
            crate::protocol::Capability::BufferedProfile
        } else {
            crate::protocol::Capability::OneShot
        }],
        role: crate::protocol::WorkerRole::Implementation,
        definition: candidate.implementation_configuration.record.definition,
        resolved: implementation.record.clone(),
        policy,
        execute_watchdog: PhaseTimeouts::from(repository.manifest.worker_timeouts).execute,
    };
    Ok(ResolvedCandidate {
        profile,
        fresh_profile,
        streaming_profile,
        experiment: experiment.name.to_string(),
        applicability,
        logical_selection_ids: explicit_ids
            .then(|| candidate.candidate.id.to_string())
            .into_iter()
            .chain(
                candidate
                    .specifications
                    .iter()
                    .filter(|_| explicit_ids)
                    .flat_map(|s| {
                        std::iter::once(s.specification.id.to_string())
                            .chain(s.attempt_slots.iter().map(|slot| slot.id.to_string()))
                            .chain(s.observation_slots.iter().map(|slot| slot.id.to_string()))
                    }),
            )
            .collect(),
        reuse_key,
        dataset,
        preparation: preparation.map(|p| Arc::clone(&p.snapshot)),
        implementation,
        evaluator,
        measurements,
        contract_id: repository.resources.problem_contracts[problem_name].to_string(),
        problem_semantics: contract.semantics.as_canonical().as_json().clone(),
        problem_parameters: candidate
            .problem_configuration
            .record
            .parameters
            .as_json()
            .clone(),
        implementation_parameters: candidate
            .implementation_configuration
            .record
            .parameters
            .as_json()
            .clone(),
        result_schema: contract.result_schema.as_path().to_path_buf(),
        metric_schema: contract.metric_schema.as_path().to_path_buf(),
        timeouts: PhaseTimeouts::from(repository.manifest.worker_timeouts),
        timing,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_applicability(
    candidate: &LogicalCandidatePlan,
    implementation: &ResolvedWorker,
    dataset: &DatasetSnapshot,
    dataset_instance: RecordId<DatasetInstanceRecord>,
    contract_id: String,
    policy: &crate::core::records::ExecutionPolicyRecord,
    timeouts: PhaseTimeouts,
    preparation: Option<&ResolvedPreparation>,
) -> Result<IdentifiedRecord<crate::core::applicability::ApplicabilityDecisionRecord>, RunError> {
    use crate::core::{
        applicability::{ApplicabilityDecisionRecord, ApplicabilityOutcome},
        manifest::ImplementationCapability,
    };
    let declared = candidate
        .implementation_capabilities
        .iter()
        .any(|c| c.capability == ImplementationCapability::Applicability);
    if !declared {
        return Ok(identify_record(ApplicabilityDecisionRecord {
            candidate_id: candidate.candidate.id,
            outcome: ApplicabilityOutcome::Applicable,
            code: "unconditional_one_shot".into(),
            reason: "The implementation declares support for every admitted configuration.".into(),
            checked_inputs: None,
            evidence: None,
            details: None,
        })?);
    }
    let private = Builder::new().prefix("metewand-applicability-").tempdir()?;
    let view = dataset.artifact.private_view(private.path())?;
    let problem_view = preparation
        .map(|p| p.snapshot.artifact.private_view(private.path()))
        .transpose()?;
    let manifest_path = if let Some(path) = &dataset.manifest {
        view.directory().join(path)
    } else {
        let path = private.path().join("unit-dataset-manifest.json");
        fs::write(
            &path,
            b"{\"complete\":true,\"files\":[],\"schema_version\":1}",
        )?;
        path
    };
    let manifest = CanonicalValue::from_slice(&fs::read(&manifest_path)?)?;
    let problem_parameters = candidate
        .problem_configuration
        .record
        .parameters
        .as_json()
        .clone();
    let implementation_parameters = candidate
        .implementation_configuration
        .record
        .parameters
        .as_json()
        .clone();
    let mut checked_inputs = json!({
        "dataset_instance": dataset_instance,
        "dataset_manifest": manifest.as_json(),
        "dataset_manifest_path": dataset.manifest,
        "problem_contract_id": contract_id,
        "problem_parameters": problem_parameters,
        "implementation_parameters": implementation_parameters,
    });
    if let Some(preparation) = preparation {
        checked_inputs["problem_preparation"] = json!(artifact_id(&preparation.snapshot.artifact)?);
    }
    let checked_inputs = canonical(checked_inputs)?;
    implementation.verify()?;
    dataset.verify()?;
    let checked = (|| {
        let process = crate::runtime::local_worker::launch_trusted_local_worker(
            &implementation.launch,
            private.path(),
            WorkerLogLimits::new(64 * 1024, 64 * 1024),
        )?;
        let mut session = crate::runtime::worker_session::WorkerSession::connect(
            process,
            crate::protocol::WorkerRole::Implementation,
            implementation.identity.clone(),
            &[crate::protocol::Capability::Applicability],
            timeouts,
        )?;
        session.set_problem_directory(
            problem_view
                .as_ref()
                .map(|view| text_path(view.directory()))
                .transpose()?,
        )?;
        let environment = session.environment().map(|environment| {
            let directory = environment.working_directory.to_string_lossy();
            let private_directory = private.path().to_string_lossy();
            let variables: BTreeMap<_, _> = environment
                .environment_variables
                .iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        value
                            .replace(directory.as_ref(), "{worker}")
                            .replace(private_directory.as_ref(), "{private}"),
                    )
                })
                .collect();
            {
                let mut record =
                    serde_json::to_value(environment).expect("typed worker environment");
                record["working_directory"] = json!("{worker}");
                record["environment_variables"] = json!(variables);
                record
            }
        });
        let checked = session.check_applicability(
            view.directory().to_string_lossy().into_owned(),
            manifest_path.to_string_lossy().into_owned(),
            contract_id,
            problem_parameters,
            implementation_parameters,
        );
        let stopped = session.shutdown();
        let (_, response) = checked?;
        stopped?;
        Ok::<_, RunError>((response, environment))
    })();
    // Verify after every exit path, including handshake and callback failures.
    view.verify()?;
    if let Some(view) = &problem_view {
        view.verify()?;
    }
    dataset.verify()?;
    implementation.verify()?;
    if CanonicalValue::from_slice(&fs::read(&manifest_path)?)? != manifest {
        return Err(RunError::ChangedInput);
    }
    let (response, environment) = checked?;
    let outcome = match response.outcome {
        crate::protocol::ApplicabilityOutcome::Applicable => ApplicabilityOutcome::Applicable,
        crate::protocol::ApplicabilityOutcome::NotApplicable => ApplicabilityOutcome::NotApplicable,
    };
    Ok(identify_record(ApplicabilityDecisionRecord {
        candidate_id: candidate.candidate.id,
        outcome,
        code: response.code,
        reason: response.reason,
        checked_inputs: Some(checked_inputs.as_json().clone()),
        details: response.details,
        evidence: Some(json!({"worker": record_document(&implementation.record)?,
            "wire_protocol_version": crate::protocol::WIRE_PROTOCOL_VERSION,
            "environment": environment, "controls": crate::core::controls::local_control_report(policy)})),
    })?)
}

pub(super) fn resolve_worker(
    repository: &CheckedRepository,
    worker: &WorkerDefinition,
    private_root: &Path,
) -> Result<ResolvedWorker, RunError> {
    resolve_worker_with_lock(repository, worker, private_root, None)
}

pub(crate) fn resolve_worker_with_lock(
    repository: &CheckedRepository,
    worker: &WorkerDefinition,
    private_root: &Path,
    locked: Option<&crate::runtime::lockfile::VerifiedLock>,
) -> Result<ResolvedWorker, RunError> {
    resolve_worker_with_sources(
        repository,
        worker,
        private_root,
        locked,
        &mut WorkerSources::default(),
    )
}

#[derive(Default)]
struct WorkerSources(BTreeMap<Vec<PathBuf>, Arc<Snapshot>>);

impl WorkerSources {
    fn snapshot(
        &mut self,
        repository: &CheckedRepository,
        patterns: &[RepositoryPath],
        private_root: &Path,
    ) -> Result<Arc<Snapshot>, RunError> {
        match self.0.entry(source_key(patterns)) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(Arc::clone(entry.get())),
            std::collections::btree_map::Entry::Vacant(entry) => Ok(Arc::clone(
                entry.insert(Arc::new(snapshot(repository, patterns, private_root)?)),
            )),
        }
    }
}

fn resolve_worker_with_sources(
    repository: &CheckedRepository,
    worker: &WorkerDefinition,
    private_root: &Path,
    locked: Option<&crate::runtime::lockfile::VerifiedLock>,
    worker_sources: &mut WorkerSources,
) -> Result<ResolvedWorker, RunError> {
    let (program, arguments, patterns, environment, transport) = match worker {
        WorkerDefinition::Command(worker) => (
            worker.program.clone(),
            worker
                .args
                .iter()
                .map(|argument| launch_argument(argument))
                .collect::<Result<Vec<_>, _>>()?,
            worker.sources.as_deref(),
            &worker.environment,
            worker.protocol_transport,
        ),
        WorkerDefinition::Interpreted(worker) => {
            let program = match worker.runner {
                InterpretedRunner::Python => "python3",
                InterpretedRunner::R => "Rscript",
                InterpretedRunner::Julia => "julia",
            };
            let mut args = vec![LaunchArgument::Source(
                worker.entrypoint.as_path().to_path_buf(),
            )];
            args.extend(
                worker
                    .args
                    .iter()
                    .map(|argument| launch_argument(argument))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            (
                program.to_owned(),
                args,
                Some(worker.sources.as_slice()),
                &worker.environment,
                worker.protocol_transport,
            )
        }
    };
    if locked.is_none()
        && !matches!(
            repository.manifest.environments[environment],
            EnvironmentDefinition::Local { .. }
        )
    {
        return Err(unsupported(format!(
            "environment `{environment}` requires preparation with metewand lock and execution with run --locked"
        )));
    }
    if let Some(lock) = locked
        && let crate::core::lockfile::LockedEnvironment::Apptainer(image) =
            lock.environment(environment)?
    {
        #[cfg(target_os = "linux")]
        return resolve_image_worker(
            repository,
            worker,
            private_root,
            lock,
            &crate::core::lockfile::LockedEnvironment::Apptainer(image.clone()),
            program,
            arguments,
            patterns,
            transport,
            worker_sources,
        );
        #[cfg(not(target_os = "linux"))]
        {
            let _ = image;
            return Err(unsupported("Apptainer requires Linux"));
        }
    }
    if let Some(lock) = locked
        && let crate::core::lockfile::LockedEnvironment::Oci(image) =
            lock.environment(environment)?
    {
        #[cfg(target_os = "linux")]
        return resolve_image_worker(
            repository,
            worker,
            private_root,
            lock,
            &crate::core::lockfile::LockedEnvironment::Oci(image.clone()),
            program,
            arguments,
            patterns,
            transport,
            worker_sources,
        );
        #[cfg(not(target_os = "linux"))]
        {
            let _ = image;
            return Err(unsupported("OCI execution requires Linux"));
        }
    }
    if transport == Some(ProtocolTransport::Stdio) {
        return Err(unsupported(
            "local workers require dedicated protocol pipes",
        ));
    }
    let sources = patterns
        .map(|patterns| worker_sources.snapshot(repository, patterns, private_root))
        .transpose()?;
    let locked_environment = locked
        .map(|lock| lock.environment(environment))
        .transpose()?;
    let find_executable = |name: &str| -> Result<PathBuf, RunError> {
        if let Some(environment) = locked_environment {
            Ok(crate::runtime::lockfile::locked_program(environment, name)?)
        } else {
            find_program(&repository.root, name)
        }
    };
    let source_program = !Path::new(&program).is_absolute()
        && Path::new(&program).components().count() > 1
        && repository.root.join(&program).is_file()
        && patterns.is_some();
    let original_executable = if source_program {
        find_program(&repository.root, &program)?
    } else {
        find_executable(&program)?
    };
    let mut arguments = arguments;
    let mut executable = original_executable.clone();
    // Windows virtual environments copy their interpreters. Moving a PATH-selected
    // interpreter into a source snapshot would separate it from pyvenv.cfg.
    let repository_program = !cfg!(windows)
        || Path::new(&program).is_absolute()
        || Path::new(&program).components().count() > 1;
    if repository_program
        && let Ok(relative) = fs::canonicalize(&original_executable)?.strip_prefix(&repository.root)
    {
        let sources = sources.as_ref().ok_or_else(|| {
            unsupported("repository command programs must be included in `sources`")
        })?;
        executable = sources.directory.path().join(relative);
        if !executable.is_file() {
            return Err(unsupported(
                "the repository command program is absent from its declared `sources`",
            ));
        }
        let shebang = read_shebang(&executable)?;
        if locked_environment.is_some() && shebang.is_none() {
            return Err(RunError::Unsupported(
                "locked native executables must come from a prepared environment; source executables require a locked shebang interpreter".into(),
            ));
        }
        if let Some(bytes) = shebang {
            let line = std::str::from_utf8(&bytes)
                .map_err(|_| unsupported("worker shebang must be UTF-8"))?;
            let parts = line[2..].split_whitespace().collect::<Vec<_>>();
            let interpreter = match parts.as_slice() {
                ["/usr/bin/env", name] => *name,
                [name] => *name,
                _ => {
                    return Err(unsupported(
                        "use a single interpreter in a command worker's shebang, or declare an explicit interpreter program and arguments",
                    ));
                }
            };
            executable = find_executable(if locked_environment.is_some() {
                Path::new(interpreter)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| unsupported("invalid shebang interpreter"))?
            } else {
                interpreter
            })?;
            if fs::canonicalize(&executable)?.starts_with(&repository.root) {
                return Err(unsupported(
                    "a shebang interpreter must come from the local environment",
                ));
            }
            arguments.insert(0, LaunchArgument::Source(relative.to_path_buf()));
        }
    }
    let executable_digest = file_sha256(&executable)?;
    let environment_record = identify_record(ResolvedEnvironmentRecord {
        definition: repository.planning_catalog.environment_definitions[environment],
        fingerprint: canonical(if let Some(environment) = locked_environment {
            environment.fingerprint()
        } else {
            json!({"class": "development", "os": env::consts::OS, "architecture": env::consts::ARCH, "program_sha256": executable_digest, "dependency_closure": null})
        })?,
    })?;
    let mut normalized_arguments = Vec::new();
    let mut actual_arguments = Vec::new();
    for argument in arguments {
        if let LaunchArgument::Source(relative) = argument {
            let staged = sources
                .as_ref()
                .map(|sources| sources.directory.path().join(&relative))
                .filter(|path| path.exists())
                .ok_or_else(|| {
                    unsupported(format!(
                        "worker source argument `{}` is absent from its declared `sources`",
                        relative.display()
                    ))
                })?;
            normalized_arguments.push(format!(
                "{{sources}}/{}",
                crate::runtime::platform_fs::relative_path(&relative)?
            ));
            actual_arguments.push(text_path(&staged)?);
        } else if let LaunchArgument::Literal(argument) = argument {
            if argument.contains(&text_path(&repository.root)?)
                || argument.contains(&text_path(private_root)?)
            {
                return Err(unsupported(
                    "worker arguments may not embed workspace or temporary paths; pass declared source paths as separate arguments",
                ));
            }
            normalized_arguments.push(argument.clone());
            actual_arguments.push(argument);
        }
    }
    let source_executable = sources
        .as_ref()
        .is_some_and(|sources| executable.starts_with(sources.directory.path()));
    let mut variables = match &repository.manifest.environments[environment] {
        EnvironmentDefinition::Local {
            environment_variables,
        } => crate::runtime::worker_environment::resolve_local_environment(environment_variables)
            .map_err(|error| unsupported(error.to_string()))?,
        _ => crate::runtime::worker_environment::worker_environment_template(),
    };
    variables.insert(
        "PATH".to_owned(),
        worker_search_path(None, source_executable)?,
    );
    let function = match worker {
        WorkerDefinition::Command(worker) => {
            worker
                .args
                .starts_with(&["-m".to_owned(), "metewand".to_owned()])
                || worker
                    .args
                    .get(2)
                    .is_some_and(|arg| arg == "metewand::serve_function()")
        }
        _ => false,
    };
    if transport == Some(ProtocolTransport::Socket) || function {
        let language = adapter_language(worker, &executable)?;
        variables.insert(
            "METEWAND_PROTOCOL_TRANSPORT".to_owned(),
            "socket".to_owned(),
        );
        variables.insert("METEWAND_ADAPTER_LANGUAGE".to_owned(), language.to_owned());
        variables.insert(
            "METEWAND_ADAPTER_SHA256".to_owned(),
            crate::runtime::language_adapter::digest(language)?,
        );
    }
    let normalized_program = if let Some(sources) = &sources
        && let Ok(relative) = executable.strip_prefix(sources.directory.path())
    {
        format!(
            "{{sources}}/{}",
            crate::runtime::platform_fs::relative_path(relative)?
        )
    } else {
        format!("sha256:{executable_digest}")
    };
    let uv_environment = locked_environment.and_then(|environment| match environment {
        crate::core::lockfile::LockedEnvironment::Uv(environment) => Some(environment),
        _ => None,
    });
    let normalized_program = if let Some(environment) = uv_environment {
        if source_executable {
            normalized_program
        } else {
            crate::runtime::locked_uv::program_identity(environment, &executable)?.0
        }
    } else {
        normalized_program
    };
    let locked_search_path = if let Some(environment) = locked_environment {
        let mut paths = vec![executable.parent().expect("executable parent").to_owned()];
        if let Some(environment) = environment.nix() {
            paths.extend(environment.outputs.iter().map(|p| Path::new(p).join("bin")));
        }
        paths.dedup();
        Some(
            env::join_paths(paths)
                .map_err(|_| unsupported("invalid locked search path"))?
                .into_string()
                .map_err(|_| unsupported("locked paths must be UTF-8"))?,
        )
    } else {
        None
    };
    if uv_environment.is_some() {
        variables.insert(
            "PYTHONPYCACHEPREFIX".into(),
            "{worker}/cache/python-bytecode".into(),
        );
    }
    if let Some(path) = &locked_search_path {
        variables.insert(
            "PATH".into(),
            if uv_environment.is_some() {
                if cfg!(windows) {
                    "{environment}/Scripts"
                } else {
                    "{environment}/bin"
                }
                .to_owned()
            } else {
                path.clone()
            },
        );
    }
    let normalized_launch = identify_record(ResolvedLaunchRecord {
        environment: environment_record.id,
        program: normalized_program,
        args: normalized_arguments,
        environment_variables: variables.clone(),
        working_directory: WorkerWorkingDirectory::PrivateRunDirectory,
    })?;
    let record = ResolvedWorkerRecord {
        source_bundle: sources
            .as_ref()
            .map(|snapshot| snapshot.artifact::<SourceBundleArtifact>())
            .transpose()?,
        environment: environment_record.id,
        launch: normalized_launch.id,
    };
    let identity = identify_record(record.clone())?
        .id
        .to_string()
        .parse()
        .expect("typed resolved worker ID");
    let program_directory = if let Some(path) = locked_search_path {
        path
    } else {
        worker_search_path(executable.parent(), source_executable)?
    };
    variables.insert("PATH".to_owned(), program_directory);
    let launch = ResolvedLaunchRecord {
        environment: environment_record.id,
        program: text_path(&executable)?,
        args: actual_arguments,
        environment_variables: variables,
        working_directory: WorkerWorkingDirectory::PrivateRunDirectory,
    };
    let executable_evidence =
        crate::runtime::build_evidence::executable_evidence(if source_executable {
            &original_executable
        } else {
            &executable
        })?;
    if executable_evidence["executable_sha256"] != executable_digest {
        return Err(RunError::ChangedInput);
    }
    let mut provenance = json!({"environment": record_document(&environment_record.record)?, "launch": record_document(&normalized_launch.record)?, "worker": record_document(&record)?, "executable": executable_evidence, "undeclared_file_access": "unsupported"});
    if let Some(environment) = uv_environment {
        let (program, digest) = if source_executable {
            (
                normalized_launch.record.program.clone(),
                executable_digest.clone(),
            )
        } else {
            crate::runtime::locked_uv::program_identity(environment, &executable)?
        };
        provenance["locked_program"] = json!({"program":program,"sha256":digest});
        provenance["uv_preparation"] = json!({"generation":environment.preparation,"receipt_sha256":environment.receipt_sha256});
    }
    if let Some(lock) = locked {
        provenance["lockfile_sha256"] = json!(lock.digest);
    }
    let resolved = ResolvedWorker {
        launch,
        identity,
        record,
        sources,
        executable,
        executable_digest,
        provenance,
    };
    if let Some(lock) = locked
        && !lock.lock.workers.is_empty()
    {
        lock.verify_worker(repository, worker, &resolved.lock_record(environment))?;
    }
    Ok(resolved)
}

fn adapter_language(
    worker: &WorkerDefinition,
    executable: &Path,
) -> Result<&'static str, RunError> {
    if let WorkerDefinition::Interpreted(worker) = worker {
        return match worker.runner {
            InterpretedRunner::Python => Ok("python"),
            InterpretedRunner::R => Ok("r"),
            InterpretedRunner::Julia => Err(unsupported(
                "managed socket adapters require Python or R workers",
            )),
        };
    }
    let name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    if name == "rscript" {
        Ok("r")
    } else if name.starts_with("python") {
        Ok("python")
    } else {
        Err(unsupported(
            "managed socket adapters require Python or R workers",
        ))
    }
}

fn source_key(patterns: &[RepositoryPath]) -> Vec<PathBuf> {
    let mut key = patterns
        .iter()
        .map(|path| path.as_path().to_path_buf())
        .collect::<Vec<_>>();
    key.sort();
    key.dedup();
    key
}

fn snapshot(
    repository: &CheckedRepository,
    patterns: &[RepositoryPath],
    private_root: &Path,
) -> Result<Snapshot, RunError> {
    let (directory, original) = stage_snapshot(repository, patterns, private_root)?;
    let digest = hash_regular_tree(directory.path())?;
    Ok(Snapshot {
        directory,
        digest,
        original: Some(original),
    })
}

fn stage_snapshot(
    repository: &CheckedRepository,
    patterns: &[RepositoryPath],
    private_root: &Path,
) -> Result<(TempDir, OriginalSource), RunError> {
    let expected = repository.resources.source_bundles[&source_key(patterns)];
    let directory = stage_repository_sources(&repository.root, patterns, expected, private_root)
    .map_err(|error| match error {
        SourceResolutionError::ChangedSource => RunError::ChangedInput,
        SourceResolutionError::UnsupportedEntry { .. } => unsupported(
            "Gate 1 input snapshots require regular files and directories; symbolic links and special files are not supported",
        ),
        SourceResolutionError::Io(error) => RunError::Io(error),
        error => RunError::SourceResolution(error),
    })?;
    Ok((
        directory,
        (repository.root.clone(), patterns.to_vec(), expected),
    ))
}

pub(super) fn file_inventory(root: &Path) -> Result<Vec<Value>, RunError> {
    fn visit(
        root: &Path,
        path: &Path,
        files: &mut BTreeMap<PathBuf, Value>,
    ) -> Result<(), RunError> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                visit(root, &path, files)?;
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("inventory stays beneath root")
                    .to_path_buf();
                files.insert(relative.clone(), json!({"path": crate::runtime::platform_fs::relative_path(&relative)?, "sha256": file_sha256(&path)?, "size_bytes": entry.metadata()?.len(), "media_type": if path.extension().is_some_and(|extension| extension == "json") { "application/json" } else { "application/octet-stream" }}));
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files)?;
    Ok(files.into_values().collect())
}

fn find_program(root: &Path, program: &str) -> Result<PathBuf, RunError> {
    let path = if Path::new(program).is_absolute() {
        PathBuf::from(program)
    } else if Path::new(program).components().count() > 1 {
        root.join(program)
    } else if Path::new(program).components().count() == 1 {
        env::var_os("PATH")
            .and_then(|paths| {
                env::split_paths(&paths)
                    .flat_map(|path| executable_candidates(&path, program))
                    .find(|path| {
                        path.is_file()
                            && fs::metadata(path).is_ok_and(|metadata| runnable_file(&metadata))
                    })
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("cannot resolve local executable `{program}`"),
                )
            })?
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("cannot resolve repository executable `{program}`"),
        )
        .into());
    };
    #[cfg(windows)]
    let path = if !path.is_file() && path.extension().is_none() {
        path.with_extension("exe")
    } else {
        path
    };
    let selected_path = std::path::absolute(path)?;
    let path = fs::canonicalize(&selected_path)?;
    if !Path::new(program).is_absolute()
        && Path::new(program).components().count() > 1
        && !path.starts_with(root)
    {
        return Err(unsupported(
            "repository command programs must remain inside the repository; use an absolute path for an external executable",
        ));
    }
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() || !runnable_file(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("program `{program}` is not an executable regular file"),
        )
        .into());
    }
    // Python discovers a virtual environment beside the selected interpreter,
    // so following its final symlink would silently change the software context.
    if cfg!(windows) && Path::new(program).components().count() == 1 {
        Ok(selected_path)
    } else if path.starts_with(root) {
        Ok(path)
    } else {
        Ok(selected_path)
    }
}

fn runnable_file(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        crate::runtime::platform_fs::is_executable(metadata)
    }
    #[cfg(windows)]
    {
        crate::runtime::platform_fs::is_regular_file(metadata)
    }
}

fn executable_candidates(directory: &Path, program: &str) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        vec![directory.join(program)]
    }
    #[cfg(windows)]
    {
        if program.eq_ignore_ascii_case("python3") {
            vec![directory.join("python3.exe"), directory.join("python.exe")]
        } else if Path::new(program).extension().is_none() {
            vec![directory.join(format!("{program}.exe"))]
        } else {
            vec![directory.join(program)]
        }
    }
}

fn worker_search_path(
    program_directory: Option<&Path>,
    source_executable: bool,
) -> Result<String, RunError> {
    #[cfg(unix)]
    {
        Ok(if source_executable {
            "/usr/bin:/bin".to_owned()
        } else if let Some(directory) = program_directory {
            format!("{}:/usr/bin:/bin", text_path(directory)?)
        } else {
            "{program_directory}:/usr/bin:/bin".to_owned()
        })
    }
    #[cfg(windows)]
    {
        let mut paths = Vec::new();
        if !source_executable {
            paths.push(
                program_directory
                    .map_or_else(|| PathBuf::from("{program_directory}"), Path::to_path_buf),
            );
        }
        paths.extend([
            PathBuf::from("{system_root}/System32"),
            PathBuf::from("{system_root}"),
        ]);
        env::join_paths(paths)
            .map_err(|_| unsupported("worker search path cannot be represented"))?
            .into_string()
            .map_err(|_| unsupported("worker search path must be UTF-8"))
    }
}

fn executor_configuration() -> Value {
    let configuration = json!({"environment_class": "development", "isolation": "unsupported",
        "worker_cache": {"policy": "clear_all_between_slots"},
        "timeout_termination": {"interrupt": "SIGINT", "grace_ms": 100, "force": "SIGKILL", "exit_wait_ms": 1000}});
    #[cfg(windows)]
    let configuration = {
        let mut configuration = configuration;
        configuration["timeout_termination"] = json!({"interrupt": null, "grace_ms": 0,
            "force": "TerminateJobObject", "exit_wait_ms": 1000});
        configuration["transport"] = json!("windows_inherited_handles");
        configuration["storage"] =
            serde_json::to_value(crate::runtime::platform_fs::storage_evidence())
                .expect("typed storage evidence");
        configuration
    };
    configuration
}

pub(super) fn canonical(value: Value) -> Result<CanonicalValue, RunError> {
    Ok(CanonicalValue::try_from(value)?)
}

fn record_document<T: IdentityRecord>(record: &T) -> Result<Value, RunError> {
    Ok(
        serde_json::from_slice(&canonical_identity_bytes(record)?)
            .expect("identity bytes are JSON"),
    )
}

fn read_shebang(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    if !reader.fill_buf()?.starts_with(b"#!") {
        return Ok(None);
    }
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    Ok(Some(line))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn text_path(path: &Path) -> Result<String, RunError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| unsupported("Gate 1 launch paths must be UTF-8"))
}

pub(super) fn resolve_worker_timeouts(
    repository: &CheckedRepository,
) -> Result<PhaseTimeouts, RunError> {
    let timeouts = PhaseTimeouts::from(repository.manifest.worker_timeouts);
    let now = std::time::Instant::now();
    for (phase, limit) in [
        ("hello", timeouts.hello),
        ("materialize", timeouts.materialize),
        ("prepare", timeouts.prepare),
        ("execute", timeouts.execute),
        ("reset", timeouts.reset),
        ("evaluate", timeouts.evaluate),
        ("shutdown", timeouts.shutdown),
    ] {
        if limit.is_zero() || now.checked_add(limit).is_none() {
            return Err(unsupported(format!(
                "worker timeout `{phase}` cannot form a positive monotonic deadline"
            )));
        }
    }
    Ok(timeouts)
}

fn scientific_timeout(expression: Option<&str>) -> Result<Option<Duration>, RunError> {
    let Some(expression) = expression else {
        return Ok(None);
    };
    let (number, multiplier) = [("ms", 1), ("s", 1000), ("min", 60_000), ("h", 3_600_000)]
        .into_iter().find_map(|(suffix, multiplier)| expression.trim().strip_suffix(suffix)
            .map(|number| (number.trim(), multiplier)))
        .ok_or_else(|| unsupported("scientific timeouts require a positive integer followed by `ms`, `s`, `min`, or `h`"))?;
    let milliseconds = number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(multiplier))
        .filter(|number| *number > 0)
        .ok_or_else(|| unsupported("scientific timeout is zero, invalid, or too large"))?;
    let duration = Duration::from_millis(milliseconds);
    if std::time::Instant::now().checked_add(duration).is_none() {
        return Err(unsupported(
            "scientific timeout cannot be represented by the monotonic clock",
        ));
    }
    Ok(Some(duration))
}

fn unsupported(message: impl Into<String>) -> RunError {
    RunError::Unsupported(message.into())
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn resolve_image_worker(
    repository: &CheckedRepository,
    worker: &WorkerDefinition,
    private_root: &Path,
    lock: &crate::runtime::lockfile::VerifiedLock,
    image: &crate::core::lockfile::LockedEnvironment,
    program: String,
    arguments: Vec<LaunchArgument>,
    patterns: Option<&[RepositoryPath]>,
    transport: Option<ProtocolTransport>,
    worker_sources: &mut WorkerSources,
) -> Result<ResolvedWorker, RunError> {
    if transport.is_some_and(|t| t != ProtocolTransport::Socket) {
        return Err(unsupported(
            "container workers require protocol-transport: socket",
        ));
    }
    let sources = patterns
        .map(|p| worker_sources.snapshot(repository, p, private_root))
        .transpose()?;
    let mut program = program;
    let mut arguments = arguments;
    if !Path::new(&program).is_absolute() && Path::new(&program).components().count() > 1 {
        let relative = PathBuf::from(&program);
        let script=sources.as_ref().map(|s|s.directory.path().join(&relative)).filter(|p|p.is_file()).ok_or_else(||unsupported("relative container programs must be declared source scripts; image programs require a bare name or absolute path"))?;
        let bytes = read_shebang(&script)?.unwrap_or_default();
        let line = std::str::from_utf8(&bytes)
            .map_err(|_| unsupported("container source programs require a UTF-8 shebang"))?;
        let parts = line
            .strip_prefix("#!")
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>();
        program = match parts.as_slice() {
            ["/usr/bin/env", name] => (*name).to_owned(),
            [name] => (*name).to_owned(),
            _ => {
                return Err(unsupported(
                    "container source scripts require one image interpreter; native executables must come from the image",
                ));
            }
        };
        arguments.insert(0, LaunchArgument::Source(relative));
    }
    let mut actual_args = Vec::new();
    let mut normalized_args = Vec::new();
    for argument in arguments {
        match argument {
            LaunchArgument::Source(path) => {
                let staged = sources
                    .as_ref()
                    .ok_or_else(|| unsupported("missing container worker sources"))?
                    .directory
                    .path()
                    .join(&path);
                if !staged.is_file() {
                    return Err(unsupported(
                        "container source argument is absent from sources",
                    ));
                }
                actual_args.push(text_path(&staged)?);
                normalized_args.push(format!("{{sources}}/{}", path.display()));
            }
            LaunchArgument::Literal(arg) => {
                if arg.contains(&text_path(&repository.root)?)
                    || arg.contains(&text_path(private_root)?)
                {
                    return Err(unsupported(
                        "container arguments cannot embed workspace paths",
                    ));
                }
                actual_args.push(arg.clone());
                normalized_args.push(arg);
            }
        }
    }
    let name = crate::runtime::lockfile::environment_name(worker);
    let environment = identify_record(ResolvedEnvironmentRecord {
        definition: repository.planning_catalog.environment_definitions[name],
        fingerprint: canonical(image.fingerprint())?,
    })?;
    let mut variables = match image {
        crate::core::lockfile::LockedEnvironment::Oci(i) => i.environment.clone(),
        _ => std::collections::BTreeMap::new(),
    };
    variables.extend(crate::runtime::worker_environment::worker_environment_template());
    if matches!(image, crate::core::lockfile::LockedEnvironment::Oci(_)) {
        variables.entry("PATH".into()).or_insert_with(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
        });
    }
    variables.insert(
        match image {
            crate::core::lockfile::LockedEnvironment::Apptainer(_) => {
                crate::runtime::apptainer::IMAGE_ENV
            }
            _ => crate::runtime::oci::IMAGE_ENV,
        }
        .into(),
        match image {
            crate::core::lockfile::LockedEnvironment::Oci(i) => i.image_id.clone(),
            _ => "{image}".into(),
        },
    );
    variables.insert("METEWAND_PROTOCOL_TRANSPORT".into(), "socket".into());
    let language = match worker {
        WorkerDefinition::Interpreted(w) => match w.runner {
            InterpretedRunner::Python => Some("python"),
            InterpretedRunner::R => Some("r"),
            _ => None,
        },
        WorkerDefinition::Command(_) => {
            if Path::new(&program)
                .file_name()
                .is_some_and(|p| p.to_string_lossy().starts_with("python"))
            {
                Some("python")
            } else if program.ends_with("Rscript") {
                Some("r")
            } else {
                None
            }
        }
    };
    if let Some(language) = language {
        variables.insert("METEWAND_ADAPTER_LANGUAGE".into(), language.into());
        variables.insert(
            "METEWAND_ADAPTER_SHA256".into(),
            crate::runtime::language_adapter::digest(language)?,
        );
    }
    let normalized = identify_record(ResolvedLaunchRecord {
        environment: environment.id,
        program: program.clone(),
        args: normalized_args,
        environment_variables: variables.clone(),
        working_directory: WorkerWorkingDirectory::PrivateRunDirectory,
    })?;
    let record = ResolvedWorkerRecord {
        source_bundle: sources
            .as_ref()
            .map(|snapshot| snapshot.artifact::<SourceBundleArtifact>())
            .transpose()?,
        environment: environment.id,
        launch: normalized.id,
    };
    let identity = identify_record(record.clone())?
        .id
        .to_string()
        .parse()
        .expect("resolved worker ID");
    let mut provenance = json!({"environment":record_document(&environment.record)?,"launch":record_document(&normalized.record)?,"worker":record_document(&record)?,"locked_program":{"program":program},"lockfile_sha256":lock.digest,"undeclared_file_access":"unsupported"});
    match image {
        crate::core::lockfile::LockedEnvironment::Apptainer(image) => {
            let path = crate::runtime::apptainer::image_path(&repository.root, &image.image)?;
            provenance["apptainer"] =
                json!({"version":crate::runtime::apptainer::preflight()?,"image":path});
            variables.insert(
                crate::runtime::apptainer::IMAGE_ENV.into(),
                text_path(&path)?,
            );
        }
        _ => provenance["docker"] = crate::runtime::oci::preflight()?,
    }
    variables.insert("METEWAND_OCI_SOURCE_ROOT".into(), text_path(private_root)?);
    let resolved = ResolvedWorker {
        launch: ResolvedLaunchRecord {
            environment: environment.id,
            program: program.clone(),
            args: actual_args,
            environment_variables: variables,
            working_directory: WorkerWorkingDirectory::PrivateRunDirectory,
        },
        identity,
        record,
        sources,
        executable: PathBuf::from(program),
        executable_digest: String::new(),
        provenance,
    };
    if !lock.lock.workers.is_empty() {
        lock.verify_worker(repository, worker, &resolved.lock_record(name))?;
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::scientific_timeout;
    use std::time::Duration;

    #[test]
    fn command_adapter_selection_uses_only_the_executable_name() {
        use crate::core::manifest::{CommandWorker, WorkerDefinition};
        let worker = WorkerDefinition::Command(CommandWorker {
            program: "unused".to_owned(),
            args: vec![],
            sources: None,
            environment: serde_json::from_value(serde_json::json!("local")).unwrap(),
            protocol_transport: None,
        });
        for (path, language) in [
            ("rscript-env/bin/python3", "python"),
            ("rscript-env/bin/python3.14t", "python"),
            ("rscript-env/Python.exe", "python"),
            ("python-env/bin/Rscript", "r"),
            ("python-env/Rscript.exe", "r"),
        ] {
            assert_eq!(
                super::adapter_language(&worker, std::path::Path::new(path)).unwrap(),
                language
            );
        }
        assert!(
            super::adapter_language(&worker, std::path::Path::new("python-env/solver")).is_err()
        );
    }

    #[test]
    #[cfg(unix)]
    fn local_interpreter_preserves_symlinked_virtual_environment() {
        let root = tempfile::tempdir().unwrap();
        let venv = root.path().join(".venv");
        let output = std::process::Command::new("python3")
            .args(["-m", "venv", "--without-pip", "--symlinks"])
            .arg(&venv)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        let selected = venv.join("bin/python3");
        assert!(
            std::fs::symlink_metadata(&selected)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let output = std::process::Command::new(&selected)
            .args([
                "-c",
                "import sysconfig; print(sysconfig.get_path('purelib'))",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let packages = String::from_utf8(output.stdout).unwrap();
        std::fs::write(
            std::path::Path::new(packages.trim()).join("metewand_venv_probe.py"),
            "VALUE = 42\n",
        )
        .unwrap();
        let resolved = super::find_program(root.path(), selected.to_str().unwrap()).unwrap();
        assert_eq!(resolved, selected);
        let output = std::process::Command::new(resolved)
            .args([
                "-I",
                "-c",
                "import metewand_venv_probe; print(metewand_venv_probe.VALUE)",
            ])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert_eq!(output.stdout, b"42\n");
    }

    #[test]
    fn scientific_limits_have_no_implicit_budget_and_parse_checked_units() {
        assert_eq!(scientific_timeout(None).unwrap(), None);
        for (text, milliseconds) in [
            ("1ms", 1),
            (" 2 s ", 2000),
            ("3 min", 180_000),
            ("4h", 14_400_000),
        ] {
            assert_eq!(
                scientific_timeout(Some(text)).unwrap(),
                Some(Duration::from_millis(milliseconds))
            );
        }
        for text in [
            "",
            "0 s",
            "-1 s",
            "1.5s",
            "1",
            "1 day",
            "18446744073709551615 h",
        ] {
            assert!(scientific_timeout(Some(text)).is_err(), "{text}");
        }
    }
}
