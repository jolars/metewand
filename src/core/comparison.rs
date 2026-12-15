//! User-facing comparisons projected from the same evidence as inspection.

use serde::Serialize;
use serde_json::Value;

use crate::core::run_output::RunDiagnostic;

/// One observation, or an attempt that produced no observation.
#[derive(Clone, Debug, Serialize)]
pub struct ComparisonRow<M = Value> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Value>,
    pub candidate_id: String,
    pub attempt_id: String,
    pub observation_id: Option<String>,
    pub experiment: Option<String>,
    pub case: Option<String>,
    pub dataset: Option<String>,
    pub problem: Option<String>,
    pub implementation: Option<String>,
    pub parameters: Value,
    pub implementation_repetition: Option<u64>,
    pub measurement_index: Option<u64>,
    pub retry_index: u64,
    pub status: String,
    pub valid: Option<bool>,
    pub completion: Option<String>,
    pub selected: Option<bool>,
    pub metrics: M,
    pub primary_time: Option<String>,
    pub primary_time_ns: Option<u64>,
    pub primary_time_status: String,
    pub timed_wall_time_ns: Option<u64>,
    pub timed_wall_time_status: String,
    pub timing_scope: Option<String>,
    pub instrumented_time_ns: Option<u64>,
    pub instrumented_scope: Option<String>,
    pub diagnostic: Option<RunDiagnostic>,
}

/// Scientific coordinates shared by the members of a registered one-shot block.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonKey {
    pub benchmark: String,
    pub experiment: String,
    pub problem_instance_id: String,
    pub implementation_repetition: u64,
    pub implementation_seed: u64,
    pub measurement_index: u64,
    pub paired_group_id: Option<String>,
}

impl ComparisonKey {
    pub fn id(&self) -> Result<String, crate::core::canonical::CanonicalJsonError> {
        use sha2::{Digest, Sha256};
        let canonical = crate::core::canonical::CanonicalValue::try_from(serde_json::json!(self))?;
        let mut hash = Sha256::new();
        hash.update(b"metewand-comparison-block-v1\0");
        hash.update(canonical.to_canonical_bytes()?);
        Ok(crate::core::materialization::hex(
            crate::core::records::ContentDigest::new(hash.finalize().into()),
        ))
    }
}

pub const COMPARISON_REGISTRATION_EVENT: &str = "comparison_members_registered";

/// A slot's coordinates and its implementation label, available before dispatch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonMemberRegistration {
    pub key: ComparisonKey,
    pub slot_id: String,
    pub candidate_id: String,
    pub resolved_specification_id: String,
    pub implementation: String,
}

#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonRegistration {
    pub schema_version: u32,
    pub members: Vec<ComparisonMemberRegistration>,
}

/// Accumulate primary times only after every member has an accepted observation.
#[derive(Default)]
pub struct CompleteRounds {
    pub count: u64,
    pub member_times: std::collections::BTreeMap<String, u128>,
}

impl CompleteRounds {
    pub fn add(&mut self, times: impl IntoIterator<Item = (String, u64)>) {
        self.count += 1;
        for (member, time) in times {
            *self.member_times.entry(member).or_default() += u128::from(time);
        }
    }

    pub fn stop_reason(
        &self,
        policy: crate::core::manifest::AdaptiveMeasurementRepetitions,
    ) -> Option<crate::core::manifest::AdaptiveMeasurementStop> {
        let minimum = self
            .member_times
            .values()
            .copied()
            .min()
            .unwrap_or_default();
        policy.stop_reason(self.count, minimum)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PairedMeasurementProgress {
    pub id: String,
    pub complete_rounds: u64,
    pub stop_reason: Option<crate::core::manifest::AdaptiveMeasurementStop>,
}
