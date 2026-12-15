use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::core::{
    comparison::{ComparisonKey, ComparisonMemberRegistration},
    export::analysis::{
        AnalysisComparisonBlock, AnalysisComparisonMember, AnalysisComparisons, AnalysisSlot,
        ComparisonMemberStatus,
    },
};

use super::{ExportError, Inspection, Record, text};

pub(super) fn project(
    slots: &[AnalysisSlot],
    records: &[Record<'_>],
    inspection: &Inspection,
    tables: &BTreeMap<&str, Vec<Value>>,
) -> Result<AnalysisComparisons, ExportError> {
    let graph = inspection.records();
    let mut legacy = BTreeMap::new();
    for record in records {
        let Some(slot_id) = record.slot_id else {
            continue;
        };
        if !inspection.comparison_members().contains_key(slot_id)
            && record.slot["kind"] == "one_shot"
            && let Some(run) = record.run_id.and_then(|id| graph.get(id))
            && run.record["definition"]["adaptive_measurements"].is_null()
            && let Some(member) = legacy_member(record, slot_id, &run.record)
        {
            legacy.insert(slot_id, member);
        }
    }
    let eligible = tables["resolved-attempt-slot"]
        .iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let run = graph.get(row["resolved_run_id"].as_str()?)?;
            (row["kind"] == "one_shot"
                && run.record["definition"]["adaptive_measurements"].is_null())
            .then_some(id)
        })
        .collect::<BTreeSet<_>>();
    let mut blocks = BTreeMap::<_, Vec<_>>::new();
    let mut unmapped_comparison_slot_ids = Vec::new();
    for slot in slots {
        let member = inspection
            .comparison_members()
            .get(&slot.id)
            .or_else(|| legacy.get(slot.id.as_str()));
        let Some(member) = member else {
            if eligible.contains(slot.id.as_str()) {
                unmapped_comparison_slot_ids.push(slot.id.clone());
            }
            continue;
        };
        let status = match slot.state.as_str() {
            "satisfied" => ComparisonMemberStatus::Accepted,
            "active" => ComparisonMemberStatus::Active,
            "pending" => ComparisonMemberStatus::Pending,
            "retry_required" => ComparisonMemberStatus::RetryRequired,
            _ => {
                return Err(ExportError::InvalidEvidence(
                    "invalid one-shot comparison slot state",
                ));
            }
        };
        blocks
            .entry(member.key.clone())
            .or_default()
            .push(AnalysisComparisonMember {
                slot_id: slot.id.clone(),
                candidate_id: slot.candidate_id.clone(),
                resolved_specification_id: slot.resolved_specification_id.clone(),
                implementation: member.implementation.clone(),
                status,
                selected_observation_id: slot.selected_observation_ids.first().cloned(),
            });
    }
    let comparison_blocks = blocks
        .into_iter()
        .map(|(key, mut members)| {
            members
                .sort_by(|a, b| (&a.candidate_id, &a.slot_id).cmp(&(&b.candidate_id, &b.slot_id)));
            Ok(AnalysisComparisonBlock {
                id: key.id()?,
                key,
                members,
            })
        })
        .collect::<Result<Vec<_>, ExportError>>()?;
    Ok(AnalysisComparisons {
        comparison_blocks,
        paired_measurement_groups: inspection
            .paired_measurement_groups()
            .values()
            .cloned()
            .collect(),
        unmapped_comparison_slot_ids,
    })
}

fn legacy_member(
    record: &Record<'_>,
    slot_id: &str,
    run: &Value,
) -> Option<ComparisonMemberRegistration> {
    let context = &record.provenance()["data"]["context"];
    let display = &context["comparison"];
    let block = &context["scheduling"]["comparison_block"];
    Some(ComparisonMemberRegistration {
        key: ComparisonKey {
            benchmark: text(&context["analysis"], "benchmark")?,
            experiment: text(display, "experiment")?,
            problem_instance_id: text(&run["definition"], "problem_instance")?,
            implementation_repetition: block["implementation_repetition"].as_u64()?,
            implementation_seed: context["implementation_seed"].as_u64()?,
            measurement_index: block["measurement_index"].as_u64()?,
            paired_group_id: None,
        },
        slot_id: slot_id.into(),
        candidate_id: record.candidate_id.into(),
        resolved_specification_id: text(run, "id")?,
        implementation: text(display, "implementation")?,
    })
}

pub(super) fn select(
    comparisons: &mut AnalysisComparisons,
    records: &[&Record<'_>],
    slots: &[AnalysisSlot],
    ids: &BTreeSet<&str>,
    selectors: &[String],
) {
    let selected_slots = records
        .iter()
        .filter_map(|record| record.slot_id)
        .collect::<BTreeSet<_>>();
    let selected_candidates = records
        .iter()
        .filter_map(|record| {
            selectors
                .iter()
                .any(|id| {
                    id == record.candidate_id || (record.slot_id.is_none() && id == record.id)
                })
                .then_some(record.candidate_id)
        })
        .collect::<BTreeSet<_>>();
    let selected = |slot: &str, candidate: &str| {
        selected_slots.contains(slot) || selected_candidates.contains(candidate)
    };
    comparisons.comparison_blocks.retain_mut(|block| {
        if !block
            .members
            .iter()
            .any(|member| selected(&member.slot_id, &member.candidate_id))
        {
            return false;
        }
        for member in &mut block.members {
            if !selected(&member.slot_id, &member.candidate_id)
                || member
                    .selected_observation_id
                    .as_deref()
                    .is_some_and(|id| !ids.contains(id))
            {
                member.status = ComparisonMemberStatus::Filtered;
                member.selected_observation_id = None;
            }
        }
        true
    });
    let groups = comparisons
        .comparison_blocks
        .iter()
        .filter_map(|block| block.key.paired_group_id.as_deref())
        .collect::<BTreeSet<_>>();
    comparisons
        .paired_measurement_groups
        .retain(|group| groups.contains(group.id.as_str()));
    let selected_slots = slots
        .iter()
        .filter(|slot| selected(&slot.id, &slot.candidate_id))
        .map(|slot| slot.id.as_str())
        .collect::<BTreeSet<_>>();
    comparisons
        .unmapped_comparison_slot_ids
        .retain(|id| selected_slots.contains(id.as_str()));
}
