use std::collections::{BTreeMap, BTreeSet};

use crate::core::{canonical::MAX_SAFE_INTEGER, planning::LogicalPlan, records::AttemptSlotRole};

use super::{
    RunError, RunOptions,
    resolution::{DispatchPosition, ResolvedBatch, ResolvedRun},
};

fn is_logical_id(id: &str) -> bool {
    [
        "mw1-logical-candidate-",
        "mw1-logical-specification-",
        "mw1-logical-observation-slot-",
        "mw1-logical-attempt-slot-",
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
}

pub(super) fn preselected_ids(ids: &[String]) -> bool {
    ids.iter().all(|id| is_logical_id(id))
}

pub(super) fn preselect(
    mut plan: LogicalPlan,
    options: &RunOptions,
) -> Result<LogicalPlan, RunError> {
    if options
        .max_attempts
        .is_some_and(|bound| bound == 0 || bound > MAX_SAFE_INTEGER)
    {
        return Err(RunError::Selection(
            "maximum attempts must be a positive safe integer".into(),
        ));
    }
    if options.selected_ids.is_empty() {
        return Ok(plan);
    }
    for id in &options.selected_ids {
        let public = id.strip_prefix("run-store-v1:unconditional:").unwrap_or(id);
        let Some((kind, digest)) = public.rsplit_once('-') else {
            return Err(RunError::Selection(format!(
                "invalid selected identity `{id}`"
            )));
        };
        if ![
            "mw1-logical-candidate",
            "mw1-logical-specification",
            "mw1-logical-observation-slot",
            "mw1-logical-attempt-slot",
            "mw1-resolved-specification",
            "mw1-resolved-observation-slot",
            "mw1-resolved-attempt-slot",
            "mw1-attempt",
            "mw1-observation",
        ]
        .contains(&kind)
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(RunError::Selection(format!(
                "invalid selected identity `{id}`"
            )));
        }
    }
    let logical = options
        .selected_ids
        .iter()
        .filter(|id| is_logical_id(id))
        .collect::<BTreeSet<_>>();
    // Resolved identities require acquisition before their dependencies are known.
    if !preselected_ids(&options.selected_ids) {
        return Ok(plan);
    }
    let mut matched = BTreeSet::new();
    for experiment in &mut plan.experiments {
        let paired = experiment.candidates.iter().any(|candidate| {
            candidate
                .candidate
                .record
                .adaptive_measurements
                .is_some_and(|policy| policy.paired)
        });
        let original = experiment
            .observation_policy
            .record
            .profile
            .as_ref()
            .is_some_and(|profile| profile.as_json().get("adaptive-budget").is_some());
        let original = (original || paired).then(|| experiment.candidates.clone());
        let bound = experiment
            .observation_policy
            .record
            .profile
            .as_ref()
            .and_then(|profile| profile.as_json()["max-observations"].as_u64())
            .unwrap_or(1) as usize;
        for candidate in &mut experiment.candidates {
            for specification in &mut candidate.specifications {
                let fresh = specification
                    .observation_slots
                    .iter()
                    .any(|slot| slot.record.fresh.is_some());
                if fresh || candidate.candidate.record.adaptive_measurements.is_some() {
                    let ids = std::iter::once(candidate.candidate.id.to_string())
                        .chain(std::iter::once(specification.specification.id.to_string()))
                        .chain(
                            specification
                                .attempt_slots
                                .iter()
                                .map(|slot| slot.id.to_string()),
                        )
                        .chain(
                            specification
                                .observation_slots
                                .iter()
                                .map(|slot| slot.id.to_string()),
                        )
                        .collect::<BTreeSet<_>>();
                    let matches = logical
                        .iter()
                        .filter(|id| ids.contains(id.as_str()))
                        .collect::<Vec<_>>();
                    if matches.is_empty() {
                        specification.attempt_slots.clear();
                        specification.observation_slots.clear();
                    }
                    for id in matches {
                        matched.insert((*id).clone());
                    }
                    continue;
                }
                let mut observations = BTreeSet::new();
                // A selected capture retains the complete producing trajectory.
                let captures = specification
                    .observation_slots
                    .chunks(bound)
                    .map(|group| {
                        (
                            group[0].id,
                            group.iter().map(|slot| slot.id).collect::<Vec<_>>(),
                        )
                    })
                    .collect::<BTreeMap<_, _>>();
                specification.attempt_slots.retain(|slot| {
                    let AttemptSlotRole::Measured { observation_slot } = slot.record.role else {
                        return true;
                    };
                    let mut ids = vec![
                        candidate.candidate.id.to_string(),
                        specification.specification.id.to_string(),
                        slot.id.to_string(),
                        observation_slot.to_string(),
                    ];
                    ids.extend(captures[&observation_slot].iter().map(ToString::to_string));
                    let selected = logical
                        .iter()
                        .filter(|id| ids.contains(id))
                        .collect::<Vec<_>>();
                    for id in &selected {
                        matched.insert((**id).clone());
                    }
                    if !selected.is_empty() {
                        observations.extend(captures[&observation_slot].iter().copied());
                    }
                    !selected.is_empty()
                });
                specification
                    .observation_slots
                    .retain(|slot| observations.contains(&slot.id));
            }
            candidate
                .specifications
                .retain(|specification| !specification.observation_slots.is_empty());
        }
        experiment
            .candidates
            .retain(|candidate| !candidate.specifications.is_empty());
        if let Some(original) = original {
            // ID filters preserve the cohort and its first planned pilot seed.
            // Resolved IDs are matched after acquisition against the same cohort.
            let comparisons = experiment
                .candidates
                .iter()
                .map(|candidate| {
                    (
                        candidate.dataset_configuration.id,
                        candidate.problem_configuration.id,
                    )
                })
                .collect::<BTreeSet<_>>();
            experiment.candidates = original
                .into_iter()
                .filter(|candidate| {
                    comparisons.contains(&(
                        candidate.dataset_configuration.id,
                        candidate.problem_configuration.id,
                    ))
                })
                .collect();
        }
    }
    plan.experiments
        .retain(|experiment| !experiment.candidates.is_empty());
    for id in logical {
        if !matched.contains(id) {
            return Err(RunError::Selection(format!(
                "selected identity `{id}` matches no measured slot"
            )));
        }
    }
    Ok(plan)
}

pub(super) fn rebuild_batches(
    resolved: &mut ResolvedRun,
    schedule: Vec<(usize, usize)>,
) -> Result<(), RunError> {
    let mut batches = Vec::new();
    let mut start = 0;
    while start < schedule.len() {
        let candidate = &resolved.candidates[schedule[start].0];
        let mut end = start + 1;
        while end < schedule.len()
            && resolved.candidates[schedule[end].0].experiment == candidate.experiment
        {
            end += 1;
        }
        let bound = candidate.reuse_key.policy.max_concurrency;
        let lanes = bound.min((end - start) as u64) as usize;
        let mut batch_start = start;
        let mut batch_index = 0;
        while batch_start < end {
            let (first_candidate, first_measurement) = schedule[batch_start];
            let dataset = resolved.candidates[first_candidate].measurements[first_measurement]
                .scheduling
                .comparison_block
                .dataset_instance;
            let mut batch_end = batch_start;
            let first_round = super::paired::round(
                &resolved.candidates[first_candidate].measurements[first_measurement],
            );
            let mut repetitions = BTreeSet::new();
            let mut adaptive_series = BTreeSet::new();
            while batch_end < end && batch_end - batch_start < lanes {
                let (candidate, measurement) = schedule[batch_end];
                let slot = &resolved.candidates[candidate].measurements[measurement];
                if slot.scheduling.comparison_block.dataset_instance != dataset
                    || super::paired::round(slot) != first_round
                {
                    break;
                }
                if slot.specification.record.adaptive_measurements.is_some()
                    && !adaptive_series.insert(slot.specification.id)
                {
                    break;
                }
                if slot.fresh.is_some()
                    && !repetitions.insert((
                        slot.specification.id,
                        slot.scheduling.comparison_block.measurement_index,
                    ))
                {
                    break;
                }
                batch_end += 1;
            }
            for (lane, &(candidate, measurement)) in
                schedule[batch_start..batch_end].iter().enumerate()
            {
                resolved.candidates[candidate].measurements[measurement].concurrency =
                    Some(DispatchPosition {
                        max_concurrency: bound,
                        batch_index,
                        batch_size: batch_end - batch_start,
                        lane_index: lane,
                    });
            }
            batches.push(ResolvedBatch {
                slots: batch_start..batch_end,
                lane_count: lanes,
            });
            batch_start = batch_end;
            batch_index += 1;
        }
        start = end;
    }
    resolved.schedule = schedule;
    resolved.batches = batches;
    Ok(())
}
