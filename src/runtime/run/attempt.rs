use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::core::{
    canonical::CanonicalValue,
    records::{
        ContentDigest, IdentifiedRecord, MetricsArtifact, RecordId, RunAttemptOutcome,
        RunAttemptRecord, RunObservationRecord,
    },
    run_documents::attempt_document,
};

use crate::runtime::{
    fixed_dataset_run::FixedDatasetResult,
    publication::{
        PublicationRequest, SavedData, copy_buffer, copy_prepared, link_buffered_result,
        prepare_fixed_dataset, prepare_observation, published_observation_data,
    },
    run_store::{
        ArtifactKind, ArtifactRegistration, AttemptPhase, ClaimDisposition, LeaseRequest,
        OwnedAttempt, RetryAuthorization, RunStore, RunStoreError, TerminalOutcome,
    },
};

use super::{RunError, resolution::ResolvedMeasurement};

const LEASE_DURATION_NS: u64 = 30_000_000_000;

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock follows epoch")
        .as_nanos()
        .try_into()
        .expect("epoch nanoseconds fit u64")
}

pub(super) struct AttemptExecution {
    store: RunStore,
    profile_references: Vec<(String, String)>,
    buffered_metrics: BTreeMap<RecordId<MetricsArtifact>, PathBuf>,
    owned: Arc<Mutex<OwnedAttempt>>,
    owner: String,
    heartbeat: Option<LeaseHeartbeat>,
}

struct LeaseHeartbeat {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<Result<(), RunStoreError>>,
}

impl LeaseHeartbeat {
    fn start(store: &RunStore, owned: Arc<Mutex<OwnedAttempt>>) -> Result<Self, RunError> {
        let mut store = store.reconnect()?;
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("metewand-lease".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    receiver.recv_timeout(Duration::from_secs(5))
                {
                    let owned = owned.lock().expect("lease owner lock");
                    let current = now();
                    if let Err(error) = store.renew(&owned, current + LEASE_DURATION_NS, current) {
                        if store.attempt_is_terminal(owned.id())? {
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
                Ok(())
            })?;
        Ok(Self { stop, thread })
    }

    fn finish(self) -> Result<(), RunError> {
        let _ = self.stop.send(());
        self.thread
            .join()
            .map_err(|_| RunError::ExecutionThreadPanic)??;
        Ok(())
    }
}

pub(super) struct PublishedObservation {
    pub record: IdentifiedRecord<RunObservationRecord>,
    pub directory: String,
    pub result: SavedData,
    pub metrics: SavedData,
}

impl PublishedObservation {
    fn new(
        root: &Path,
        artifact: &ArtifactRegistration,
        record: IdentifiedRecord<RunObservationRecord>,
    ) -> Result<Self, RunError> {
        let (result, metrics) = published_observation_data(root, artifact, &record.record)?;
        Ok(Self {
            record,
            directory: artifact.relative_path.clone(),
            result,
            metrics,
        })
    }
}

impl AttemptExecution {
    pub fn reserve(
        store: &RunStore,
        measurement: &ResolvedMeasurement,
        retry: bool,
    ) -> Result<Option<Self>, RunError> {
        let mut store = store.reconnect()?;
        let token = tempfile::Builder::new()
            .prefix("metewand-owner-")
            .tempdir()?;
        let owner = token.path().to_string_lossy().into_owned();
        if crate::runtime::run_stop::requested() {
            return Ok(None);
        }
        let started = now();
        let owned = match store.reserve(
            measurement.attempt_slot,
            RetryAuthorization::Next { retry },
            LeaseRequest {
                id: format!("reservation:{owner}"),
                owner_token: owner.clone(),
                expires_at_ns: started + LEASE_DURATION_NS,
            },
            started,
        ) {
            Ok(owned) => owned,
            Err(RunStoreError::SatisfiedSlot | RunStoreError::RetryNotAuthorized) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let owned = Arc::new(Mutex::new(owned));
        // The shared writer claim protects the run for this coordinator's
        // lifetime. Shared writes refresh their leases when they fence.
        let heartbeat = if store.is_shared() {
            None
        } else {
            Some(LeaseHeartbeat::start(&store, owned.clone())?)
        };
        Ok(Some(Self {
            profile_references: vec![],
            buffered_metrics: BTreeMap::new(),
            store,
            owned,
            owner,
            heartbeat,
        }))
    }

    pub fn output_root(&self) -> std::path::PathBuf {
        self.store.root().to_owned()
    }

    pub fn retry_index(&self) -> u64 {
        self.owned.lock().expect("lease owner lock").retry_index()
    }

    pub fn advance(&mut self, phase: AttemptPhase) -> Result<(), RunStoreError> {
        let mut owned = self.owned.lock().expect("lease owner lock");
        *owned = self.store.advance(&owned, phase, now())?;
        Ok(())
    }

    pub fn reserve_fresh_time(
        &mut self,
        limit: Option<Duration>,
    ) -> Result<Option<Duration>, RunError> {
        let owned = self.owned.lock().expect("lease owner lock");
        Ok(self
            .store
            .reserve_fresh_time(
                &owned,
                limit.and_then(|v| u64::try_from(v.as_nanos()).ok()),
                now(),
            )?
            .map(Duration::from_nanos))
    }

    pub fn record_fresh_time(
        &mut self,
        measurements: &crate::core::measurements::ExecutionMeasurements,
    ) -> Result<(), RunError> {
        use crate::core::measurements::Measurement;
        let measured = match measurements.timed_wall_time_ns {
            Measurement::Complete { value } | Measurement::Partial { value, .. } => value,
            Measurement::Unavailable {
                reason: crate::core::measurements::MissingReason::NotStarted,
            } => 0,
            Measurement::Unavailable { .. } => return Ok(()),
        };
        let owned = self.owned.lock().expect("lease owner lock");
        self.store.record_fresh_time(&owned, measured, now())?;
        Ok(())
    }

    pub fn fresh_budget_exhausted(&self) -> Result<bool, RunError> {
        let owned = self.owned.lock().expect("lease owner lock");
        Ok(self.store.fresh_budget_exhausted(&owned)?)
    }

    pub fn publish_result(
        &mut self,
        result: &FixedDatasetResult,
        request: PublicationRequest<'_>,
    ) -> Result<
        (
            IdentifiedRecord<RunAttemptRecord>,
            String,
            PublishedObservation,
        ),
        RunError,
    > {
        let mut prepared = prepare_fixed_dataset(result, request)?;
        let success = matches!(
            prepared.attempt.record.outcome,
            RunAttemptOutcome::Accepted { .. }
        );
        let superseded = if success {
            let mut owned = self.owned.lock().expect("lease owner lock");
            let current = now();
            let finalization = self.store.begin_finalization(
                &owned,
                LeaseRequest {
                    id: format!("finalization:{}", self.owner),
                    owner_token: self.owner.clone(),
                    expires_at_ns: current + LEASE_DURATION_NS,
                },
                current,
            )?;
            *owned = finalization.attempt;
            finalization.disposition == ClaimDisposition::Superseded
        } else {
            self.advance(AttemptPhase::Finalizing)?;
            false
        };
        if superseded {
            prepared.attempt.record.outcome = RunAttemptOutcome::Superseded {
                observation: Some(prepared.observation.id),
            };
        }
        let owned = self.owned.lock().expect("lease owner lock").clone();
        let observation = self.store.publish_artifact(
            &owned,
            ArtifactKind::Observation,
            |path| copy_prepared(prepared.observation_files.path(), path),
            now,
        )?;
        let output = PublishedObservation::new(
            self.store.root(),
            &observation.artifact,
            prepared.observation,
        )?;
        self.store.register_observation(
            &owned,
            &output.record,
            &observation.artifact,
            success
                && !superseded
                && !matches!(
                    output.record.record.profile,
                    Some(crate::core::records::ProfileObservationRecord::Fresh(_))
                ),
            now(),
        )?;
        let outcome = terminal(&prepared.attempt.record.outcome)?;
        let document = attempt_document(&prepared.attempt.record)
            .map_err(io::Error::other)?
            .to_canonical_bytes()?;
        let published = self.store.publish_finalization(
            &owned,
            outcome,
            &[("observation".into(), observation.artifact.id)],
            |path| {
                copy_prepared(prepared.attempt_files.path(), path)?;
                std::fs::write(path.join("attempt.json"), &document)
            },
            now,
        )?;
        self.finish_heartbeat()?;
        Ok((prepared.attempt, published.artifact.relative_path, output))
    }

    pub fn publish_buffer(
        &mut self,
        directory: &Path,
        digest: ContentDigest,
    ) -> Result<ArtifactRegistration, RunError> {
        let owned = self.owned.lock().expect("lease owner lock").clone();
        let published = self.store.publish_artifact(
            &owned,
            ArtifactKind::Other,
            |path| copy_buffer(directory, path, digest).map_err(io::Error::other),
            now,
        )?;
        self.profile_references
            .push(("buffer".into(), published.artifact.id.clone()));
        Ok(published.artifact)
    }

    pub fn publish_profile_observation(
        &mut self,
        result: &FixedDatasetResult,
        request: PublicationRequest<'_>,
        published_snapshot: Option<&Path>,
    ) -> Result<PublishedObservation, RunError> {
        let (record, files) = prepare_observation(result, &request, published_snapshot.is_some())?;
        let metrics_id = record.record.metrics.id;
        let metrics = self.buffered_metrics.get(&metrics_id);
        let owned = self.owned.lock().expect("lease owner lock").clone();
        let published = self.store.publish_artifact(
            &owned,
            ArtifactKind::Observation,
            |path| {
                if let Some(snapshot) = published_snapshot {
                    fs::copy(
                        files.path().join("observation.json"),
                        path.join("observation.json"),
                    )?;
                    let destination = path.join("metrics.json");
                    if let Some(existing) = metrics {
                        fs::hard_link(existing, &destination)?;
                        if fs::read(&destination)? != result.metrics_bytes {
                            return Err(io::Error::other("published metrics changed"));
                        }
                    } else {
                        fs::copy(files.path().join("metrics.json"), destination)?;
                    }
                    link_buffered_result(snapshot, &path.join("result"), result.result_tree_hash)
                        .map_err(io::Error::other)?;
                } else {
                    copy_prepared(files.path(), path)?;
                }
                Ok(())
            },
            now,
        )?;
        if published_snapshot.is_some() {
            self.buffered_metrics.entry(metrics_id).or_insert_with(|| {
                self.store
                    .root()
                    .join(&published.artifact.relative_path)
                    .join("metrics.json")
            });
        }
        let output = PublishedObservation::new(self.store.root(), &published.artifact, record)?;
        self.store.register_observation(
            &owned,
            &output.record,
            &published.artifact,
            false,
            now(),
        )?;
        self.profile_references
            .push(("observation".into(), published.artifact.id));
        Ok(output)
    }

    pub fn publish_profile(&mut self, record: &mut RunAttemptRecord) -> Result<String, RunError> {
        use crate::core::records::ProfileAttemptStatus;
        let RunAttemptOutcome::Profile { status, .. } = &mut record.outcome else {
            return Err(RunError::Unsupported("expected profile outcome".into()));
        };
        if *status == ProfileAttemptStatus::Accepted {
            let mut owned = self.owned.lock().expect("lease owner lock");
            let current = now();
            let finalization = self.store.begin_finalization(
                &owned,
                LeaseRequest {
                    id: format!("finalization:{}", self.owner),
                    owner_token: self.owner.clone(),
                    expires_at_ns: current + LEASE_DURATION_NS,
                },
                current,
            )?;
            *owned = finalization.attempt;
            if finalization.disposition == ClaimDisposition::Superseded {
                *status = ProfileAttemptStatus::Superseded;
            }
        } else {
            self.advance(AttemptPhase::Finalizing)?;
        }
        let owned = self.owned.lock().expect("lease owner lock").clone();
        let document = attempt_document(record)
            .map_err(io::Error::other)?
            .to_canonical_bytes()?;
        let published = self.store.publish_finalization(
            &owned,
            terminal(&record.outcome)?,
            &self.profile_references,
            |path| std::fs::write(path.join("attempt.json"), &document),
            now,
        )?;
        self.finish_heartbeat()?;
        Ok(published.artifact.relative_path)
    }

    pub fn publish_failure(&mut self, record: &RunAttemptRecord) -> Result<String, RunError> {
        self.advance(AttemptPhase::Finalizing)?;
        let owned = self.owned.lock().expect("lease owner lock").clone();
        let document = attempt_document(record)
            .map_err(io::Error::other)?
            .to_canonical_bytes()?;
        let published = self.store.publish_finalization(
            &owned,
            terminal(&record.outcome)?,
            &[],
            |path| std::fs::write(path.join("attempt.json"), &document),
            now,
        )?;
        self.finish_heartbeat()?;
        Ok(published.artifact.relative_path)
    }

    fn finish_heartbeat(&mut self) -> Result<(), RunError> {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.finish()?;
        }
        Ok(())
    }
}

impl Drop for AttemptExecution {
    fn drop(&mut self) {
        let _ = self.finish_heartbeat();
    }
}

fn terminal(outcome: &RunAttemptOutcome) -> Result<TerminalOutcome, RunError> {
    Ok(match outcome {
        RunAttemptOutcome::Profile {
            status,
            reason,
            diagnostic,
            ..
        } => match status {
            crate::core::records::ProfileAttemptStatus::Accepted => TerminalOutcome::Accepted,
            crate::core::records::ProfileAttemptStatus::Censored => TerminalOutcome::Censored {
                reason: reason.clone(),
            },
            crate::core::records::ProfileAttemptStatus::Superseded => TerminalOutcome::Superseded,
            crate::core::records::ProfileAttemptStatus::Failed => TerminalOutcome::Failed {
                code: diagnostic
                    .as_ref()
                    .map_or("profile_failure", |d| d.code.as_str())
                    .to_owned(),
                details: CanonicalValue::try_from(serde_json::json!({"message":reason}))?,
            },
        },
        RunAttemptOutcome::Censored { reason, .. } => TerminalOutcome::Censored {
            reason: reason.clone(),
        },
        RunAttemptOutcome::Accepted { .. } => TerminalOutcome::Accepted,
        RunAttemptOutcome::Superseded { .. } => TerminalOutcome::Superseded,
        RunAttemptOutcome::Failed { diagnostic, .. } => TerminalOutcome::Failed {
            code: diagnostic.code.clone(),
            details: CanonicalValue::try_from(
                serde_json::json!({"message": diagnostic.message, "details": diagnostic.details.as_ref().map(CanonicalValue::as_json)}),
            )?,
        },
    })
}
