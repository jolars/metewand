//! Cohort binding and admission for paired one-shot measurements.

use std::{collections::BTreeMap, sync::Arc};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{
    core::{
        comparison::{ComparisonKey, ComparisonMemberRegistration, CompleteRounds},
        records::ContentDigest,
    },
    runtime::run_store::{RunStore, SlotDelivery, SlotRegistration},
};

use super::{
    RunError,
    resolution::{ResolvedMeasurement, ResolvedRun, canonical},
};

type Position = (usize, usize);
type Round = (ContentDigest, u64);

pub(super) fn round(slot: &ResolvedMeasurement) -> Option<Round> {
    Some((
        slot.specification.record.paired_measurement_group?,
        slot.scheduling.comparison_block.measurement_index,
    ))
}

pub(super) fn group_id(
    benchmark: &str,
    experiment: &str,
    problem: crate::core::records::RecordId<crate::core::records::ProblemInstanceRecord>,
    repetition: u64,
    mut specifications: Vec<
        crate::core::records::RecordId<crate::core::records::ResolvedOneShotSpecificationRecord>,
    >,
) -> Result<ContentDigest, RunError> {
    specifications.sort_unstable();
    specifications.dedup();
    let key = canonical(json!({
        "kind": "paired-measurement-group-v1",
        "benchmark": benchmark,
        "experiment": experiment,
        "problem_instance": problem,
        "implementation_repetition": repetition,
        "specifications": specifications,
    }))?;
    Ok(ContentDigest::new(
        Sha256::digest(key.to_canonical_bytes()?).into(),
    ))
}

pub(super) fn bind(run: &mut ResolvedRun) -> Result<(), RunError> {
    let mut groups = BTreeMap::<_, Vec<Position>>::new();
    for (candidate, resolved) in run.candidates.iter().enumerate() {
        for (index, slot) in resolved.measurements.iter().enumerate() {
            if let Some(policy) = slot.specification.record.adaptive_measurements
                && policy.paired
            {
                groups
                    .entry((
                        resolved.experiment.clone(),
                        slot.specification.record.problem_instance,
                        slot.scheduling.comparison_block.implementation_repetition,
                        slot.seed_digest,
                    ))
                    .or_default()
                    .push((candidate, index));
            }
        }
    }
    for ((experiment, problem, repetition, _), positions) in groups {
        let specifications = positions
            .iter()
            .map(|&(c, i)| run.candidates[c].measurements[i].specification.id)
            .collect();
        let benchmark = run.candidates[positions[0].0].measurements[positions[0].1].provenance_base
            ["analysis"]["benchmark"]
            .as_str()
            .expect("benchmark");
        let group = group_id(benchmark, &experiment, problem, repetition, specifications)?;
        for (candidate, index) in positions {
            let slot = &mut run.candidates[candidate].measurements[index];
            Arc::make_mut(&mut slot.specification)
                .record
                .paired_measurement_group = Some(group);
            slot.rebind()?;
        }
    }
    Ok(())
}

pub(super) fn order(run: &ResolvedRun, schedule: &mut [Position]) {
    if !schedule
        .iter()
        .any(|&(c, i)| round(&run.candidates[c].measurements[i]).is_some())
    {
        return;
    }
    let mut first = BTreeMap::new();
    let mut positions = BTreeMap::new();
    for (index, &(c, i)) in schedule.iter().enumerate() {
        let coordinate = round(&run.candidates[c].measurements[i]);
        let key = coordinate.map_or((index, 0), |(group, round)| {
            (*first.entry(group).or_insert(index), round)
        });
        positions.insert((c, i), key);
    }
    schedule.sort_by_key(|position| positions[position]);
}

pub(super) fn registration(slot: &ResolvedMeasurement) -> ComparisonMemberRegistration {
    let context = &slot.provenance_base;
    let block = slot.scheduling.comparison_block;
    ComparisonMemberRegistration {
        key: ComparisonKey {
            benchmark: context["analysis"]["benchmark"]
                .as_str()
                .expect("benchmark")
                .into(),
            experiment: context["comparison"]["experiment"]
                .as_str()
                .expect("experiment")
                .into(),
            problem_instance_id: slot.specification.record.problem_instance.to_string(),
            implementation_repetition: block.implementation_repetition,
            implementation_seed: slot.seed,
            measurement_index: block.measurement_index,
            paired_group_id: round(slot).map(|(group, _)| crate::core::materialization::hex(group)),
        },
        slot_id: slot.attempt_slot.to_string(),
        candidate_id: slot.candidate.to_string(),
        resolved_specification_id: slot.specification.id.to_string(),
        implementation: context["comparison"]["implementation"]
            .as_str()
            .expect("implementation")
            .into(),
    }
}

pub(super) struct PairedRounds {
    members: BTreeMap<Round, Vec<Position>>,
    progress: BTreeMap<ContentDigest, RoundProgress>,
}

#[derive(Default)]
struct RoundProgress {
    accepted: CompleteRounds,
    checked: Option<(u64, bool)>,
}

impl PairedRounds {
    pub(super) fn new(run: &ResolvedRun) -> Self {
        let mut members = BTreeMap::<_, Vec<_>>::new();
        for &(c, i) in &run.schedule {
            if let Some(round) = round(&run.candidates[c].measurements[i]) {
                members.entry(round).or_default().push((c, i));
            }
        }
        Self {
            members,
            progress: BTreeMap::new(),
        }
    }

    pub(super) fn admit(
        &mut self,
        run: &ResolvedRun,
        store: &mut RunStore,
        slot: &ResolvedMeasurement,
        coordinate: Round,
    ) -> Result<bool, RunError> {
        let (group, index) = coordinate;
        let progress = self.progress.entry(group).or_default();
        if let Some((previous, admitted)) = progress.checked {
            if previous == index {
                return Ok(admitted);
            }
            if admitted {
                let mut times = Vec::new();
                for &(c, i) in &self.members[&(group, previous)] {
                    let member = &run.candidates[c].measurements[i];
                    let Some(time) = store.accepted_primary_time(member.attempt_slot)? else {
                        break;
                    };
                    times.push((member.specification.id.to_string(), time));
                }
                if times.len() == self.members[&(group, previous)].len() {
                    progress.accepted.add(times);
                }
            }
        }
        let policy = slot
            .specification
            .record
            .adaptive_measurements
            .expect("paired policy");
        let admit =
            index == progress.accepted.count && progress.accepted.stop_reason(policy).is_none();
        if admit {
            let registrations = self.members[&coordinate]
                .iter()
                .map(|&(c, i)| {
                    let slot = &run.candidates[c].measurements[i];
                    Ok(SlotRegistration {
                        candidate: slot.candidate,
                        specification: &slot.specification,
                        attempt: slot.resolve_attempt(),
                        observations: slot.resolve_observations()?,
                        delivery: SlotDelivery::OneShot,
                        comparison: Some(registration(slot)),
                    })
                })
                .collect::<Result<Vec<_>, RunError>>()?;
            store.register_slots(registrations)?;
        }
        progress.checked = Some((index, admit));
        Ok(admit)
    }
}
