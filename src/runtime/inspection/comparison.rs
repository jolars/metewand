use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::core::{
    comparison::{
        COMPARISON_REGISTRATION_EVENT, ComparisonMemberRegistration, ComparisonRegistration,
        CompleteRounds, PairedMeasurementProgress,
    },
    manifest::AdaptiveMeasurementRepetitions,
};

use super::InspectionError;

#[derive(Default)]
pub(super) struct RegisteredComparisons {
    pub members: BTreeMap<String, ComparisonMemberRegistration>,
    pub groups: BTreeMap<String, PairedMeasurementProgress>,
}

impl RegisteredComparisons {
    pub(super) fn project(
        tables: &BTreeMap<&str, Vec<Value>>,
        primary_times: &BTreeMap<String, u64>,
    ) -> Result<Self, InspectionError> {
        let invalid = || InspectionError::Invalid("invalid comparison registration evidence");
        let mut comparisons = Self::default();
        for row in &tables["event"] {
            if row["kind"] != COMPARISON_REGISTRATION_EVENT {
                continue;
            }
            let event: ComparisonRegistration =
                serde_json::from_value(row["payload"].clone()).map_err(|_| invalid())?;
            if event.schema_version != 1 || event.members.is_empty() {
                return Err(invalid());
            }
            for member in event.members {
                if comparisons
                    .members
                    .insert(member.slot_id.clone(), member)
                    .is_some()
                {
                    return Err(invalid());
                }
            }
        }
        let runs = tables["resolved-specification"]
            .iter()
            .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
            .collect::<BTreeMap<_, _>>();
        let mut groups = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
        let mut validated = 0;
        for slot in &tables["resolved-attempt-slot"] {
            let slot_id = slot["id"].as_str().ok_or_else(invalid)?;
            let run = slot["resolved_run_id"]
                .as_str()
                .and_then(|id| runs.get(id))
                .ok_or_else(invalid)?;
            let group = run["definition"]["paired_measurement_group"].as_str();
            let measured = slot["role"] == "measurement" && slot["kind"] == "one_shot";
            let Some(member) = comparisons.members.get(slot_id) else {
                if measured && group.is_some() {
                    return Err(invalid());
                }
                continue;
            };
            let key = &member.key;
            if !measured
                || slot["resolved_run_id"] != member.resolved_specification_id
                || run["candidate_id"] != member.candidate_id
                || run["definition"]["problem_instance"] != key.problem_instance_id
                || group != key.paired_group_id.as_deref()
                || group.is_some() != (run["definition"]["adaptive_measurements"]["paired"] == true)
                || (group.is_none() && !run["definition"]["adaptive_measurements"].is_null())
                || key.benchmark.is_empty()
                || key.experiment.is_empty()
                || member.implementation.is_empty()
            {
                return Err(invalid());
            }
            validated += 1;
            if let Some(group) = group {
                groups
                    .entry(group)
                    .or_default()
                    .entry(key.measurement_index)
                    .or_default()
                    .push((member, *run));
            }
        }
        if validated != comparisons.members.len() {
            return Err(invalid());
        }
        for (id, rounds) in groups {
            let first = rounds.get(&0).ok_or_else(invalid)?;
            let first_run = first[0].1;
            let policy: AdaptiveMeasurementRepetitions =
                serde_json::from_value(first_run["definition"]["adaptive_measurements"].clone())
                    .map_err(|_| invalid())?;
            if !policy.paired {
                return Err(invalid());
            }
            let coordinates = &first[0].0.key;
            let expected = first
                .iter()
                .map(|(member, _)| &member.resolved_specification_id)
                .collect::<BTreeSet<_>>();
            let mut progress = CompleteRounds::default();
            for (index, round) in rounds {
                if index != progress.count
                    || progress.stop_reason(policy).is_some()
                    || round.len() != expected.len()
                    || round
                        .iter()
                        .map(|(member, _)| &member.resolved_specification_id)
                        .collect::<BTreeSet<_>>()
                        != expected
                    || round.iter().any(|(member, run)| {
                        let key = &member.key;
                        key.benchmark != coordinates.benchmark
                            || key.experiment != coordinates.experiment
                            || key.problem_instance_id != coordinates.problem_instance_id
                            || key.implementation_repetition
                                != coordinates.implementation_repetition
                            || key.implementation_seed != coordinates.implementation_seed
                            || run["definition"]["adaptive_measurements"]
                                != first_run["definition"]["adaptive_measurements"]
                    })
                {
                    return Err(invalid());
                }
                let times = round
                    .iter()
                    .map(|(member, _)| {
                        primary_times
                            .get(&member.slot_id)
                            .map(|&time| (member.resolved_specification_id.clone(), time))
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(times) = times {
                    progress.add(times);
                }
            }
            comparisons.groups.insert(
                id.to_owned(),
                PairedMeasurementProgress {
                    id: id.into(),
                    complete_rounds: progress.count,
                    stop_reason: progress.stop_reason(policy),
                },
            );
        }
        Ok(comparisons)
    }
}
