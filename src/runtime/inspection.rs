//! Read-only projections of checked plans and committed run-store snapshots.

mod comparison;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::core::{
    canonical::{CanonicalJsonError, CanonicalValue},
    comparison::ComparisonRow,
    identity::{IdentityError, IdentityRecord},
    inspection::{
        AttemptStatus, Explanation, InspectionRecord, ObservationStatus, SlotState, SlotStatus,
        StatusReport, StatusSummary, diagnostic_id, referenced_ids,
    },
    planning::LogicalPlan,
    records::{AttemptSlotRole, IdentifiedRecord},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::runtime::{
    evidence::{EvidenceSnapshot, index_rows},
    local_tree::file_sha256,
    publication::{PublicationError, SavedData, verify_finalized_directory},
    repository::CheckedRepository,
    run_store::RunStoreError,
};

pub(crate) fn adaptive_decisions(
    tables: &BTreeMap<&str, Vec<Value>>,
) -> Result<Vec<crate::core::adaptive::AdaptiveBudgetDecision>, InspectionError> {
    tables
        .get("event")
        .into_iter()
        .flatten()
        .filter(|event| event["kind"] == crate::runtime::run_store::adaptive::DECISION_EVENT)
        .map(|event| {
            let decision: crate::core::adaptive::AdaptiveBudgetDecision =
                serde_json::from_value(event["payload"].clone())
                    .map_err(|_| InspectionError::Invalid("invalid adaptive budget decision"))?;
            decision
                .validate_format()
                .map_err(InspectionError::Invalid)?;
            Ok(decision)
        })
        .collect()
}

pub(crate) fn calibration_slots(tables: &BTreeMap<&str, Vec<Value>>) -> BTreeSet<String> {
    let runs = calibration_specifications(tables);
    tables
        .get("resolved-attempt-slot")
        .into_iter()
        .flatten()
        .filter(|slot| {
            slot["resolved_run_id"]
                .as_str()
                .is_some_and(|id| runs.contains(id))
        })
        .filter_map(|slot| slot["id"].as_str().map(str::to_owned))
        .collect()
}

pub(crate) fn calibration_specifications<'a>(
    tables: &'a BTreeMap<&str, Vec<Value>>,
) -> BTreeSet<&'a str> {
    tables
        .get("resolved-specification")
        .into_iter()
        .flatten()
        .filter(|run| run["definition"]["calibration"].is_object())
        .filter_map(|run| run["id"].as_str())
        .collect()
}

/// An in-memory inspection view. It never initializes, recovers, or writes a run.
#[derive(Default)]
pub struct Inspection {
    registered_comparisons: comparison::RegisteredComparisons,
    adaptive_measurements: Vec<crate::core::run_output::AdaptiveMeasurementProgress>,
    adaptive_budgets: Vec<crate::core::adaptive::AdaptiveBudgetDecision>,
    fresh_sequences: Vec<crate::core::profile::FreshSequenceProgress>,
    records: BTreeMap<String, InspectionRecord>,
    // Run reports resolve metrics during output. Inspection and export keep
    // complete documents available for their other projections.
    saved_metrics: Option<BTreeMap<String, SavedData>>,
    slots: Vec<SlotStatus>,
    attempts: Vec<AttemptStatus>,
    observations: Vec<ObservationStatus>,
    benchmark: Option<String>,
    manifest_hash: Option<String>,
    output_directory: Option<String>,
    current_slots: Option<BTreeSet<String>>,
}

impl Inspection {
    /// Projects comparisons only from committed records and verified artifacts.
    pub fn comparison_rows(&self) -> Vec<ComparisonRow> {
        self.comparison_rows_with(|_| true, |id| self.metrics(id))
    }

    pub(crate) fn run_comparison_rows(
        &self,
        candidates: &BTreeSet<String>,
    ) -> Vec<ComparisonRow<Option<SavedData>>> {
        let metrics = self.saved_metrics.as_ref().expect("run inspection");
        self.comparison_rows_with(
            |row| candidates.contains(&row.candidate_id),
            |id| id.and_then(|id| metrics.get(id)).cloned(),
        )
    }

    fn comparison_rows_with<M>(
        &self,
        include: impl Fn(&ComparisonRow<M>) -> bool,
        metrics: impl Fn(Option<&str>) -> M,
    ) -> Vec<ComparisonRow<M>> {
        let mut rows = Vec::new();
        let mut by_attempt = BTreeMap::<_, Vec<_>>::new();
        for observation in &self.observations {
            by_attempt
                .entry(observation.attempt_id.as_str())
                .or_default()
                .push(observation);
        }
        for attempt in self.attempts.iter().filter(|a| !a.calibration) {
            if let Some(observations) = by_attempt.get(attempt.id.as_str()) {
                rows.extend(
                    observations
                        .iter()
                        .map(|observation| {
                            self.comparison_row(attempt, Some(observation), &metrics)
                        })
                        .filter(&include),
                );
            } else {
                let row = self.comparison_row(attempt, None, &metrics);
                if include(&row) {
                    rows.push(row);
                }
            }
        }
        rows.sort_by(|a, b| {
            (
                &a.candidate_id,
                a.implementation_repetition,
                a.measurement_index,
                a.retry_index,
                &a.attempt_id,
                &a.observation_id,
            )
                .cmp(&(
                    &b.candidate_id,
                    b.implementation_repetition,
                    b.measurement_index,
                    b.retry_index,
                    &b.attempt_id,
                    &b.observation_id,
                ))
        });
        rows
    }

    pub(crate) fn observation_comparisons(&self) -> impl Iterator<Item = (&str, ComparisonRow)> {
        let attempts = self
            .attempts
            .iter()
            .filter(|attempt| !attempt.calibration)
            .map(|attempt| (attempt.id.as_str(), attempt))
            .collect::<BTreeMap<_, _>>();
        self.observations.iter().filter_map(move |observation| {
            let attempt = attempts.get(observation.attempt_id.as_str())?;
            Some((
                observation.id.as_str(),
                self.comparison_row(attempt, Some(observation), |id| self.metrics(id)),
            ))
        })
    }

    fn metrics(&self, id: Option<&str>) -> Value {
        id.and_then(|id| self.records.get(id))
            .map_or(Value::Null, |r| r.record["document"]["data"].clone())
    }

    fn comparison_row<M>(
        &self,
        attempt: &AttemptStatus,
        observation: Option<&ObservationStatus>,
        metrics: impl FnOnce(Option<&str>) -> M,
    ) -> ComparisonRow<M> {
        let empty = Value::Null;
        let source_id = observation.map_or(attempt.id.as_str(), |o| o.id.as_str());
        let document = self
            .records
            .get(source_id)
            .map(|r| &r.record["document"])
            .unwrap_or(&empty);
        let provenance = &document["provenance"]["data"];
        let context = &provenance["context"];
        let display = &context["comparison"];
        let label = |key: &str| display[key].as_str().map(str::to_owned);
        let slot = self
            .records
            .get(&attempt.slot_id)
            .map(|r| &r.record)
            .unwrap_or(&empty);
        let run = slot["resolved_run_id"]
            .as_str()
            .and_then(|id| self.records.get(id))
            .map(|r| &r.record)
            .unwrap_or(&empty);
        let candidate_id = context["logical_candidate_id"]
            .as_str()
            .or_else(|| run["candidate_id"].as_str())
            .unwrap_or(&attempt.slot_id)
            .to_owned();
        let block = &context["scheduling"]["comparison_block"];
        let timing = |key: &str| {
            document["timing"][key]
                .as_u64()
                .or_else(|| document["timing"][key]["value"].as_u64())
                .or_else(|| provenance["measurements"][key]["value"].as_u64())
        };
        let timing_status = |key: &str| {
            if document["timing"][key].is_u64() {
                "complete".to_owned()
            } else {
                document["timing"][key]["status"]
                    .as_str()
                    .or_else(|| provenance["measurements"][key]["status"].as_str())
                    .unwrap_or("unavailable")
                    .to_owned()
            }
        };
        let primary_time = document["timing"]["primary_time"]
            .as_str()
            .or_else(|| context["execution_policy"]["primary_time"].as_str());
        let primary_key = match primary_time {
            Some("timed_wall_time") => Some("timed_wall_time_ns"),
            Some("implementation_time") => Some("implementation_time_ns"),
            Some("cpu_time") => Some("cpu_time_ns"),
            _ => None,
        };
        let diagnostic = attempt
            .diagnostic_id
            .as_ref()
            .and_then(|id| self.records.get(id))
            .map(|r| crate::core::run_output::RunDiagnostic {
                code: r.record["code"].as_str().unwrap_or("unknown").to_owned(),
                message: r.record["message"]
                    .as_str()
                    .unwrap_or("No diagnostic message recorded.")
                    .to_owned(),
            });
        let parameters = if display["parameters"].is_object() {
            display["parameters"].clone()
        } else {
            json!({"dataset": context["dataset_materialization"]["derivation"]["parameters"],
                "problem": provenance["execution"]["problem_parameters"],
                "implementation": provenance["execution"]["implementation_parameters"]})
        };
        ComparisonRow {
            profile: document.get("profile").cloned(),
            candidate_id,
            attempt_id: attempt.id.clone(),
            observation_id: observation.map(|o| o.id.clone()),
            experiment: label("experiment"),
            case: label("case"),
            dataset: label("dataset"),
            problem: label("problem"),
            implementation: label("implementation"),
            parameters,
            implementation_repetition: block["implementation_repetition"].as_u64(),
            measurement_index: block["measurement_index"].as_u64(),
            retry_index: attempt.retry_index,
            status: attempt.state.clone(),
            valid: observation.map(|o| o.valid),
            completion: observation.map(|o| o.completion.clone()),
            selected: observation.map(|o| o.selected),
            metrics: metrics(document["metrics"]["id"].as_str()),
            primary_time: primary_time.map(str::to_owned),
            primary_time_ns: primary_key.and_then(timing),
            primary_time_status: primary_key
                .map(timing_status)
                .unwrap_or_else(|| "unavailable".to_owned()),
            timed_wall_time_ns: timing("timed_wall_time_ns"),
            timed_wall_time_status: timing_status("timed_wall_time_ns"),
            timing_scope: context["timing_scope"].as_str().map(str::to_owned),
            instrumented_time_ns: document["profile"]["instrumented_time_ns"].as_u64(),
            instrumented_scope: document["profile"]["instrumented_scope"]
                .as_str()
                .map(str::to_owned),
            diagnostic,
        }
    }

    pub(crate) fn run_attempts(&self) -> &[AttemptStatus] {
        &self.attempts
    }

    pub(crate) fn run_observations(&self) -> &[ObservationStatus] {
        &self.observations
    }

    pub(crate) fn run_fresh_sequences(&self) -> &[crate::core::profile::FreshSequenceProgress] {
        &self.fresh_sequences
    }

    pub(crate) fn records(&self) -> &BTreeMap<String, InspectionRecord> {
        &self.records
    }

    pub(crate) fn into_records(self) -> BTreeMap<String, InspectionRecord> {
        self.records
    }

    /// Adds the complete logical graph, including warm-ups and definitions.
    pub fn add_repository(
        &mut self,
        repository: &CheckedRepository,
        plan: &LogicalPlan,
    ) -> Result<(), InspectionError> {
        self.benchmark = Some(repository.manifest.name.to_string());
        self.manifest_hash = Some(repository.manifest_hash.to_string());
        self.records.extend(repository.resources.records.clone());
        let mut current_slots = BTreeSet::new();
        for experiment in &plan.experiments {
            self.add_identified(&experiment.execution_policy)?;
            self.add_identified(&experiment.observation_policy)?;
            for candidate in &experiment.candidates {
                if let Some(profile) = &candidate.profile_policy {
                    self.add_identified(profile)?;
                }
                self.add_identified(&candidate.dataset_configuration)?;
                self.add_identified(&candidate.problem_configuration)?;
                self.add_identified(&candidate.implementation_configuration)?;
                self.add_identified(&candidate.candidate)?;
                for specification in &candidate.specifications {
                    self.add_identified(&specification.specification)?;
                    for slot in &specification.observation_slots {
                        self.add_identified(slot)?;
                    }
                    for slot in &specification.attempt_slots {
                        self.add_identified(slot)?;
                        if matches!(slot.record.role, AttemptSlotRole::Measured { .. }) {
                            current_slots.insert(slot.id.to_string());
                            if candidate.candidate.record.adaptive_measurements.is_some() {
                                continue;
                            }
                            self.slots.push(SlotStatus {
                                calibration: false,
                                logical_slot_id: slot.id.to_string(),
                                resolved_slot_id: None,
                                logical_run_id: specification.specification.id.to_string(),
                                resolved_run_id: None,
                                candidate_id: candidate.candidate.id.to_string(),
                                in_current_plan: Some(true),
                                state: SlotState::Pending,
                                attempt_ids: Vec::new(),
                                selected_observation_ids: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
        self.current_slots = Some(current_slots);
        Ok(())
    }

    fn add_identified<T: IdentityRecord>(
        &mut self,
        record: &IdentifiedRecord<T>,
    ) -> Result<(), InspectionError> {
        self.records
            .insert(record.id.to_string(), InspectionRecord::identified(record)?);
        Ok(())
    }

    /// Reads committed coordination and verifies every registered artifact.
    /// No acceptance is inferred from orphan directories or staging contents.
    pub fn add_store(&mut self, root: &Path) -> Result<(), InspectionError> {
        use crate::runtime::run_store::reader::SnapshotPurpose;
        let purpose = if self.saved_metrics.is_some() {
            SnapshotPurpose::Comparison
        } else {
            SnapshotPurpose::Inspection
        };
        let snapshot = EvidenceSnapshot::read_for(root, purpose)?;
        self.add_snapshot(&snapshot)
    }

    pub(crate) fn read_for_run(root: &Path) -> Result<Self, InspectionError> {
        let mut inspection = Self {
            saved_metrics: Some(BTreeMap::new()),
            ..Self::default()
        };
        inspection.add_store(root)?;
        Ok(inspection)
    }

    pub(crate) fn add_snapshot(
        &mut self,
        snapshot: &EvidenceSnapshot,
    ) -> Result<(), InspectionError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        self.output_directory = Some(snapshot.root.to_string_lossy().into_owned());
        self.adaptive_budgets = adaptive_decisions(&snapshot.tables)?;
        for decision in &self.adaptive_budgets {
            self.records.insert(
                decision.group_id.clone(),
                InspectionRecord::new(
                    decision.group_id.clone(),
                    "adaptive-budget",
                    json!(decision),
                ),
            );
        }
        let pilot_slots = calibration_slots(&snapshot.tables);
        for (&kind, rows) in &snapshot.tables {
            if kind.starts_with("fresh-")
                || matches!(
                    kind,
                    "event"
                        | "attempt-artifact"
                        | "observation-artifact"
                        | "slot-membership"
                        | "attempt-transition"
                        | "observation-selection"
                )
            {
                continue;
            }
            for row in rows {
                let id = string(row, "id")?;
                let mut record = InspectionRecord::new(id.clone(), kind, row.clone());
                if kind == "stored-artifact" {
                    record
                        .paths
                        .push(snapshot.reported_path(&string(row, "path")?));
                }
                self.records.insert(id, record);
            }
        }
        for artifact in &snapshot.tables["stored-artifact"] {
            self.read_artifact(snapshot, artifact)?;
        }
        let dispositions = index_rows(
            snapshot
                .tables
                .get("fresh-disposition")
                .map_or(&[], Vec::as_slice),
            "slot_id",
        );
        if let Some(progress) = snapshot.tables.get("fresh-sequence") {
            let calibration_runs = calibration_specifications(&snapshot.tables);
            let progress_by_repetition = progress
                .iter()
                .filter_map(|row| {
                    let id = row["resolved_specification_id"].as_str()?;
                    let repetition = row["measurement_index"].as_u64()?;
                    Some(((id, repetition), row))
                })
                .collect::<BTreeMap<_, _>>();
            self.fresh_sequences = progress
                .iter()
                .filter(|p| {
                    !p["resolved_specification_id"]
                        .as_str()
                        .is_some_and(|id| calibration_runs.contains(id))
                })
                .map(|p| {
                    serde_json::from_value(p.clone())
                        .map_err(|_| InspectionError::Invalid("invalid fresh progress"))
                })
                .collect::<Result<_, _>>()?;
            for member in &snapshot.tables["fresh-member"] {
                let id = string(member, "slot_id")?;
                let progress = member["resolved_run_id"]
                    .as_str()
                    .zip(member["measurement_index"].as_u64())
                    .and_then(|key| progress_by_repetition.get(&key));
                let disposition = dispositions.get(id.as_str()).and_then(|rows| rows.first());
                if let Some(record) = self.records.get_mut(&id) {
                    record.record["fresh_sequence"] = json!({"delivery":"fresh_sequence","measurement_basis":"executor_observed","measurement_index":member["measurement_index"],"schedule_index":member["schedule_index"],"observation_slot_id":member["observation_slot_id"],"observation_control":member["control"],"progress":progress,"disposition":disposition.map(|d|&d["reason"]),"causing_attempt_id":disposition.map(|d|&d["causing_attempt_id"])});
                }
            }
            for budget in &snapshot.tables["fresh-budget"] {
                if let Some(record) = self.records.get_mut(&string(budget, "attempt_id")?) {
                    record.record["fresh_budget"] = budget.clone();
                }
            }
        }
        let events_by_attempt = self
            .saved_metrics
            .is_none()
            .then(|| index_rows(&snapshot.tables["event"], "attempt_id"));
        for row in &snapshot.tables["attempt"] {
            let id = string(row, "id")?;
            let finished_at_ns = optional_string(row, "finished_at_ns")?;
            let lease_expires_at_ns = optional_string(row, "lease_expires_at_ns")?;
            let recovery_required = finished_at_ns.is_none()
                && lease_expires_at_ns
                    .as_ref()
                    .map(|time| time.parse::<u128>())
                    .transpose()
                    .map_err(|_| InspectionError::Invalid("invalid lease timestamp"))?
                    .is_none_or(|expiry| expiry <= now);
            let mut diagnostic = None;
            if let Some(code) = row["failure_code"].as_str() {
                let record = &self.records[&id].record;
                let document = &record["document"];
                let value = if document["outcome"]["diagnostic"].is_object() {
                    document["outcome"]["diagnostic"].clone()
                } else {
                    json!({"code": code, "message": record["outcome"]["details"]["diagnostic"]["message"].as_str().unwrap_or("The attempt ended without an accepted outcome."), "details": record["outcome"]["details"]})
                };
                let diagnostic_identity = diagnostic_id(&value)?.to_string();
                let mut record =
                    InspectionRecord::new(diagnostic_identity.clone(), "diagnostic", value);
                record.relate([id.clone(), string(row, "slot_id")?]);
                if let Some(existing) = self.records.get_mut(&diagnostic_identity) {
                    existing.relate(record.related_ids);
                } else {
                    self.records.insert(diagnostic_identity.clone(), record);
                }
                diagnostic = Some(diagnostic_identity);
            }
            let record = self.records.get_mut(&id).expect("registered attempt");
            if let Some(events) = &events_by_attempt {
                record.record["events"] =
                    json!(events.get(id.as_str()).map_or(&[][..], Vec::as_slice));
            }
            record.relate(diagnostic.iter().cloned());
            self.attempts.push(AttemptStatus {
                calibration: row["slot_id"]
                    .as_str()
                    .is_some_and(|id| pilot_slots.contains(id)),
                id,
                slot_id: string(row, "slot_id")?,
                retry_index: integer(row, "retry_index")?,
                state: string(row, "state")?,
                revision: integer(row, "revision")?,
                started_at_ns: string(row, "started_at_ns")?,
                updated_at_ns: string(row, "updated_at_ns")?,
                finished_at_ns,
                lease_expires_at_ns,
                recovery_required,
                artifact_id: optional_string(row, "artifact_id")?,
                diagnostic_id: diagnostic,
            });
        }
        for row in &snapshot.tables["observation"] {
            self.observations.push(ObservationStatus {
                calibration: row["attempt_slot_id"]
                    .as_str()
                    .is_some_and(|id| pilot_slots.contains(id)),
                id: string(row, "id")?,
                slot_id: string(row, "slot_id")?,
                attempt_id: string(row, "attempt_id")?,
                artifact_id: string(row, "artifact_id")?,
                valid: row["valid"]
                    .as_bool()
                    .ok_or(InspectionError::Invalid("invalid observation validity"))?,
                completion: string(row, "completion")?,
                selected: row["selected"]
                    .as_bool()
                    .ok_or(InspectionError::Invalid("invalid observation selection"))?,
            });
        }
        self.project_adaptive_measurements(&snapshot.tables)?;
        if self.saved_metrics.is_some() {
            for slot in &snapshot.tables["resolved-attempt-slot"] {
                if slot["role"] == "measurement"
                    && !self.records.contains_key(&string(slot, "resolved_run_id")?)
                {
                    return Err(InspectionError::Invalid("slot has no resolved run"));
                }
            }
            return Ok(());
        }
        for kind in ["attempt-artifact", "observation-artifact"] {
            for row in &snapshot.tables[kind] {
                let ids = referenced_ids(row);
                for id in &ids {
                    if let Some(record) = self.records.get_mut(id) {
                        record.relate(ids.clone());
                    }
                }
            }
        }
        let stored_logical = snapshot.tables["resolved-attempt-slot"]
            .iter()
            .filter(|row| {
                !row["id"]
                    .as_str()
                    .is_some_and(|id| pilot_slots.contains(id))
            })
            .map(|row| string(row, "logical_slot_id"))
            .collect::<Result<BTreeSet<_>, _>>()?;
        self.slots
            .retain(|slot| !stored_logical.contains(&slot.logical_slot_id));
        let mut attempts_by_slot = BTreeMap::<_, Vec<_>>::new();
        for attempt in &self.attempts {
            attempts_by_slot
                .entry(attempt.slot_id.as_str())
                .or_default()
                .push(attempt);
        }
        let attempt_rows = index_rows(&snapshot.tables["attempt"], "slot_id");
        let observations_by_slot = index_rows(&snapshot.tables["observation"], "attempt_slot_id");
        for row in &snapshot.tables["resolved-attempt-slot"] {
            if row["role"] != "measurement" {
                continue;
            }
            let id = string(row, "id")?;
            let run_id = string(row, "resolved_run_id")?;
            let run = &self
                .records
                .get(&run_id)
                .ok_or(InspectionError::Invalid("slot has no resolved run"))?
                .record;
            let attempts = attempts_by_slot
                .get(id.as_str())
                .map_or(&[][..], Vec::as_slice);
            let disposition = dispositions.get(id.as_str()).map_or(&[][..], Vec::as_slice);
            let state = if attempts.iter().any(|attempt| attempt.state == "accepted") {
                SlotState::Satisfied
            } else if attempts
                .iter()
                .any(|attempt| attempt.finished_at_ns.is_none() && !attempt.recovery_required)
            {
                SlotState::Active
            } else if attempts.iter().any(|attempt| attempt.recovery_required) {
                SlotState::RecoveryRequired
            } else if disposition
                .iter()
                .any(|d| d["reason"] == "skipped_target_reached")
            {
                SlotState::SkippedTargetReached
            } else if disposition
                .iter()
                .any(|d| d["reason"] == "active_time_limit")
            {
                SlotState::Censored
            } else if attempts.is_empty()
                || attempt_rows
                    .get(id.as_str())
                    .into_iter()
                    .flatten()
                    .max_by_key(|attempt| attempt["retry_index"].as_u64())
                    .is_some_and(|attempt| attempt["failure_code"] == "interrupted_attempt")
            {
                SlotState::Pending
            } else {
                SlotState::RetryRequired
            };
            let logical_slot_id = string(row, "logical_slot_id")?;
            self.slots.push(SlotStatus {
                calibration: pilot_slots.contains(&id),
                in_current_plan: self
                    .current_slots
                    .as_ref()
                    .map(|slots| slots.contains(&logical_slot_id)),
                logical_slot_id,
                resolved_slot_id: Some(id),
                logical_run_id: string(run, "logical_specification_id")?,
                resolved_run_id: Some(run_id),
                candidate_id: string(run, "candidate_id")?,
                state,
                selected_observation_ids: observations_by_slot
                    .get(row["id"].as_str().expect("validated slot ID"))
                    .into_iter()
                    .flatten()
                    .filter(|observation| observation["selected"] == true)
                    .map(|observation| string(observation, "id"))
                    .collect::<Result<_, _>>()?,
                attempt_ids: attempts.iter().map(|attempt| attempt.id.clone()).collect(),
            });
        }
        Ok(())
    }

    fn read_artifact(
        &mut self,
        snapshot: &EvidenceSnapshot,
        artifact: &Value,
    ) -> Result<(), InspectionError> {
        let root = &snapshot.data_root;
        let id = string(artifact, "id")?;
        let relative = string(artifact, "path")?;
        let path = confined(root, &relative)?;
        if artifact["storage_kind"] == "directory" {
            verify_finalized_directory(&path)?;
            if hex(snapshot
                .tree_hash(&relative)
                .map_err(PublicationError::from)?
                .bytes())
                != artifact["sha256"]
                || hex(&Sha256::digest(fs::read(path.join("manifest.json"))?))
                    != artifact["manifest_sha256"]
            {
                return Err(InspectionError::CorruptArtifact(id));
            }
            self.records
                .get_mut(&id)
                .expect("registered artifact")
                .record["manifest"] = optional_document(&path.join("manifest.json"))?
                .ok_or(InspectionError::Invalid("missing artifact inventory"))?;
        } else if artifact["storage_kind"] == "file" {
            if file_sha256(&path)? != artifact["sha256"] {
                return Err(InspectionError::CorruptArtifact(id));
            }
            return Ok(());
        } else {
            return Err(InspectionError::Invalid("unknown artifact storage kind"));
        }
        for (file, kind) in [
            ("attempt.json", "attempt"),
            ("observation.json", "observation"),
        ] {
            if artifact["kind"] != kind {
                continue;
            }
            if let Some(document) = optional_document(&path.join(file))? {
                let subject_id = string(&document, "id")?;
                // Artifact registration can precede semantic observation
                // registration. Those bytes do not establish an observation.
                let Some(record) = self.records.get_mut(&subject_id) else {
                    continue;
                };
                record.record["document"] = document.clone();
                record
                    .paths
                    .push(snapshot.reported_path(&format!("{relative}/{file}")));
                record.relate([id.clone()]);
                self.read_provenance(&document)?;
                if kind == "observation" {
                    for role in ["result", "metrics"] {
                        let reference = &document[role];
                        let content_id = string(reference, "id")?;
                        let manifest_path = if role == "metrics" {
                            string(reference, "path")?
                        } else {
                            string(&document["provenance"]["data"], "result_manifest")?
                        };
                        let manifest = confined(&path, &manifest_path)?;
                        if let Some(metrics) = &mut self.saved_metrics {
                            if role == "metrics" {
                                let sha256 = string(reference, "sha256")?;
                                metrics
                                    .entry(content_id)
                                    .or_insert_with(|| SavedData::new(manifest, sha256));
                            }
                            continue;
                        }
                        let mut content = InspectionRecord::new(
                            content_id.clone(),
                            "artifact",
                            json!({"role": role, "reference": reference, "stored_artifact_id": id}),
                        );
                        content.record["document"] = optional_document(&manifest)?.ok_or(
                            InspectionError::Invalid("missing result or metrics document"),
                        )?;
                        content.paths.push(
                            snapshot.reported_path(&format!(
                                "{relative}/{}",
                                string(reference, "path")?
                            )),
                        );
                        content.relate([id.clone(), subject_id.clone()]);
                        if let Some(existing) = self.records.get_mut(&content_id) {
                            existing.paths.extend(content.paths);
                            existing.relate(content.related_ids);
                        } else {
                            self.records.insert(content_id, content);
                        }
                    }
                }
            }
        }
        if artifact["kind"] == "attempt" {
            let outcome = optional_document(&path.join("outcome.json"))?.ok_or(
                InspectionError::Invalid("attempt artifact lacks its outcome record"),
            )?;
            let attempt_id = string(&outcome, "attempt_id")?;
            let record = self
                .records
                .get_mut(&attempt_id)
                .ok_or(InspectionError::Invalid("outcome has no committed attempt"))?;
            if record.record["state"] != outcome["state"]
                || record.record["slot_id"] != outcome["slot_id"]
                || record.record["artifact_id"] != id
            {
                return Err(InspectionError::CorruptArtifact(id));
            }
            record.record["outcome"] = outcome;
            record
                .paths
                .push(snapshot.reported_path(&format!("{relative}/outcome.json")));
            record.relate([id]);
        }
        Ok(())
    }

    fn read_provenance(&mut self, document: &Value) -> Result<(), InspectionError> {
        let context = &document["provenance"]["data"]["context"];
        for (key, kind) in [
            ("dataset_instance", "dataset-instance"),
            ("problem_instance", "problem-instance"),
            ("resolved_specification", "resolved-specification"),
            ("resolved_attempt_slot", "resolved-attempt-slot"),
            ("resolved_observation_slot", "resolved-observation-slot"),
            ("execution_policy", "execution-policy"),
        ] {
            self.add_representation(kind, &context[key])?;
        }
        for role in ["implementation", "evaluator"] {
            for (key, kind) in [
                ("environment", "resolved-environment"),
                ("launch", "resolved-launch"),
                ("worker", "resolved-worker"),
            ] {
                self.add_representation(kind, &context[role][key])?;
            }
        }
        Ok(())
    }

    fn add_representation(
        &mut self,
        kind: &str,
        representation: &Value,
    ) -> Result<(), InspectionError> {
        if representation.is_null() {
            return Ok(());
        }
        if representation["version"] != crate::core::IDENTITY_VERSION {
            return Err(InspectionError::Invalid(
                "unsupported provenance identity version",
            ));
        }
        let mut digest = Sha256::new();
        digest.update(kind.as_bytes());
        digest.update([0]);
        digest.update(CanonicalValue::try_from(representation.clone())?.to_canonical_bytes()?);
        let id = format!("mw1-{kind}-{}", hex(&digest.finalize()));
        self.records
            .entry(id.clone())
            .or_insert_with(|| InspectionRecord::new(id, kind, representation.clone()));
        Ok(())
    }

    fn connect_diagnostics(&mut self) {
        let mut diagnostics = BTreeMap::<_, Vec<_>>::new();
        for (id, record) in &self.records {
            if record.kind == "diagnostic" {
                diagnostics.insert(id.clone(), Vec::new());
            }
        }
        if diagnostics.is_empty() {
            return;
        }
        for (id, record) in &self.records {
            for other in referenced_ids(&record.record) {
                if other == *id {
                    continue;
                }
                if let Some(related) = diagnostics.get_mut(&other) {
                    related.push(id.clone());
                }
                if let Some(related) = diagnostics.get_mut(id) {
                    related.push(other);
                }
            }
        }
        for (id, related) in diagnostics {
            let record = self.records.get_mut(&id).expect("registered diagnostic");
            record.relate(related);
            record.paths.sort();
            record.paths.dedup();
        }
    }

    /// Exact lookup never accepts a prefix or falls back to a manifest name.
    pub fn explain(mut self, id: &str) -> Result<Explanation, InspectionError> {
        let subject = self.records.remove(id);
        let incoming = self.records.into_iter().filter_map(|(other_id, record)| {
            crate::core::inspection::references_id(&record.record, id).then_some(other_id)
        });
        let mut incoming = incoming.peekable();
        let mut subject = subject
            .or_else(|| {
                incoming.peek()?;
                let kind = id
                    .strip_prefix("mw1-")
                    .and_then(|value| value.rsplit_once('-'))
                    .map_or("store-reference", |(kind, _)| kind);
                Some(InspectionRecord::new(
                    id.to_owned(),
                    kind,
                    json!({"availability": "reference_only"}),
                ))
            })
            .ok_or_else(|| InspectionError::UnknownIdentity(id.to_owned()))?;
        subject.relate(incoming.chain(referenced_ids(&subject.record)));
        subject.paths.sort();
        subject.paths.dedup();
        Ok(Explanation {
            command: "explain",
            subject,
        })
    }

    fn project_adaptive_measurements(
        &mut self,
        tables: &BTreeMap<&str, Vec<Value>>,
    ) -> Result<(), InspectionError> {
        use crate::core::{
            manifest::AdaptiveMeasurementRepetitions, run_output::AdaptiveMeasurementProgress,
        };
        let mut series = BTreeMap::new();
        for run in &tables["resolved-specification"] {
            if let Some(policy) = run["definition"].get("adaptive_measurements") {
                let policy: AdaptiveMeasurementRepetitions = serde_json::from_value(policy.clone())
                    .map_err(|_| InspectionError::Invalid("invalid adaptive measurement policy"))?;
                series.insert(
                    string(run, "id")?,
                    (string(run, "candidate_id")?, policy, 0u64, 0u128),
                );
            }
        }
        let mut primary_times = BTreeMap::new();
        let accepted = self
            .attempts
            .iter()
            .filter(|a| a.state == "accepted")
            .map(|a| (a.id.as_str(), a.slot_id.as_str()))
            .collect::<BTreeMap<_, _>>();
        for observation in self.observations.iter().filter(|o| o.selected) {
            let Some(slot_id) = accepted.get(observation.attempt_id.as_str()) else {
                continue;
            };
            let slot = &self.records[*slot_id].record;
            let Some((_, _, count, time_ns)) = slot["resolved_run_id"]
                .as_str()
                .and_then(|id| series.get_mut(id))
            else {
                continue;
            };
            let timing = &self.records[&observation.id].record["document"]["timing"];
            let time = crate::core::run_documents::primary_time_ns(timing).ok_or(
                InspectionError::Invalid("adaptive measurement has no primary time"),
            )?;
            primary_times.insert((*slot_id).to_owned(), time);
            *count += 1;
            *time_ns += u128::from(time);
        }
        self.registered_comparisons =
            comparison::RegisteredComparisons::project(tables, &primary_times, &self.records)?;
        let paired_repetitions = self
            .registered_comparisons
            .members
            .values()
            .filter(|member| member.key.paired_group_id.is_some())
            .map(|member| (member.resolved_specification_id.as_str(), &member.key))
            .collect::<BTreeMap<_, _>>();
        self.adaptive_measurements.extend(series.into_iter().map(
            |(
                resolved_specification_id,
                (candidate_id, policy, accepted_measurements, time_ns),
            )| {
                AdaptiveMeasurementProgress {
                    paired_repetition: paired_repetitions.get(resolved_specification_id.as_str()).map(|key| key.implementation_repetition),
                    paired_experiment: paired_repetitions.get(resolved_specification_id.as_str()).map(|key| (key.benchmark.clone(), key.experiment.clone())),
                    paired_expected_repetitions: None,
                    candidate_id,
                    policy,
                    accepted_measurements,
                    primary_time_ns: time_ns.to_string(),
                    stop_reason: if policy.paired {
                        self.records[&resolved_specification_id].record["definition"]["paired_measurement_group"]
                            .as_str().and_then(|id| self.registered_comparisons.groups.get(id))
                            .and_then(|group| group.stop_reason)
                    } else {
                        policy.stop_reason(accepted_measurements, time_ns)
                    },
                    resolved_specification_id,
                }
            },
        ));
        Ok(())
    }

    pub(crate) fn comparison_members(
        &self,
    ) -> &BTreeMap<String, crate::core::comparison::ComparisonMemberRegistration> {
        &self.registered_comparisons.members
    }

    pub(crate) fn paired_measurement_groups(
        &self,
    ) -> &BTreeMap<String, crate::core::comparison::PairedMeasurementProgress> {
        &self.registered_comparisons.groups
    }

    pub(crate) fn adaptive_measurements(
        &self,
    ) -> &[crate::core::run_output::AdaptiveMeasurementProgress] {
        &self.adaptive_measurements
    }

    pub fn status(mut self) -> StatusReport {
        self.connect_diagnostics();
        self.slots.sort_by(|left, right| {
            (&left.logical_slot_id, &left.resolved_slot_id)
                .cmp(&(&right.logical_slot_id, &right.resolved_slot_id))
        });
        let mut summary = StatusSummary {
            attempt_slots: self.slots.iter().filter(|s| !s.calibration).count(),
            calibration_attempts: self.attempts.iter().filter(|a| a.calibration).count(),
            ..StatusSummary::default()
        };
        for slot in self.slots.iter().filter(|s| !s.calibration) {
            match slot.state {
                SlotState::SkippedTargetReached => summary.skipped_target_reached_slots += 1,
                SlotState::Censored => summary.censored_slots += 1,
                SlotState::Pending => summary.pending_slots += 1,
                SlotState::Active => summary.active_slots += 1,
                SlotState::Satisfied => summary.satisfied_slots += 1,
                SlotState::RetryRequired => summary.retry_required_slots += 1,
                SlotState::RecoveryRequired => summary.recovery_required_slots += 1,
            }
        }
        for attempt in self.attempts.iter().filter(|a| !a.calibration) {
            match attempt.state.as_str() {
                "accepted" => summary.accepted_attempts += 1,
                "failed" => summary.failed_attempts += 1,
                "superseded" => summary.superseded_attempts += 1,
                "censored" => summary.censored_attempts += 1,
                _ => summary.active_attempts += 1,
            }
        }
        summary.selected_observations = self
            .observations
            .iter()
            .filter(|observation| observation.selected && !observation.calibration)
            .count();
        StatusReport {
            adaptive_measurements: self.adaptive_measurements.clone(),
            adaptive_budgets: self.adaptive_budgets.clone(),
            comparison: self.comparison_rows(),
            fresh_sequences: self.fresh_sequences,
            command: "status",
            benchmark: self.benchmark,
            manifest_hash: self.manifest_hash,
            output_directory: self.output_directory,
            slots: self.slots,
            attempts: self.attempts,
            observations: self.observations,
            diagnostics: self
                .records
                .into_values()
                .filter(|record| record.kind == "diagnostic")
                .collect(),
            summary,
        }
    }
}

fn string(value: &Value, key: &str) -> Result<String, InspectionError> {
    value[key]
        .as_str()
        .map(str::to_owned)
        .ok_or(InspectionError::Invalid("missing string in stored record"))
}

fn optional_string(value: &Value, key: &str) -> Result<Option<String>, InspectionError> {
    if value[key].is_null() {
        Ok(None)
    } else {
        string(value, key).map(Some)
    }
}

fn integer(value: &Value, key: &str) -> Result<u64, InspectionError> {
    value[key]
        .as_u64()
        .ok_or(InspectionError::Invalid("invalid integer in stored record"))
}

fn optional_document(path: &Path) -> Result<Option<Value>, InspectionError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(CanonicalValue::from_slice(&bytes)?.into_json())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn confined(root: &Path, relative: &str) -> Result<PathBuf, InspectionError> {
    if relative.is_empty() {
        return Err(InspectionError::Invalid("empty artifact path"));
    }
    let mut path = root.to_owned();
    for component in Path::new(relative).components() {
        let Component::Normal(component) = component else {
            return Err(InspectionError::Invalid("unsafe artifact path"));
        };
        path.push(component);
        if fs::symlink_metadata(&path)?.file_type().is_symlink() {
            return Err(InspectionError::Invalid(
                "artifact path traverses a symbolic link",
            ));
        }
    }
    Ok(path)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Error)]
pub enum InspectionError {
    #[error("invalid archive collection: {0}")]
    Archive(String),
    #[error("identity `{0}` was not found in the selected plan or run store")]
    UnknownIdentity(String),
    #[error("invalid inspection evidence: {0}")]
    Invalid(&'static str),
    #[error("committed artifact `{0}` does not match its recorded contents")]
    CorruptArtifact(String),
    #[error("invalid buffered trace for attempt `{attempt_id}` at {} line {line}: {reason}", path.display())]
    InvalidTrace {
        attempt_id: String,
        path: PathBuf,
        line: usize,
        reason: String,
    },
    #[error(transparent)]
    Store(#[from] RunStoreError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error(transparent)]
    Canonical(#[from] CanonicalJsonError),
    #[error(transparent)]
    Publication(#[from] PublicationError),
}
