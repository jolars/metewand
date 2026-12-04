use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::core::{
    canonical::CanonicalValue,
    records::{RecordId, ResolvedAttemptSlotRecord},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::runtime::fault_injection::arm;
use crate::runtime::{
    local_tree::hash_local_tree,
    publication::verify_finalized_directory,
    run_store::{
        ArtifactKind, AttemptPhase, LeaseRequest, OwnedAttempt, RetryAuthorization, RunStore,
        RunStoreError, TerminalOutcome,
    },
};

fn slot(index: u8) -> RecordId<ResolvedAttemptSlotRecord> {
    RecordId::from_digest([index; 32])
}

fn lease(name: &str, expiry: u64) -> LeaseRequest {
    LeaseRequest {
        id: name.into(),
        owner_token: "owner".into(),
        expires_at_ns: expiry,
    }
}

fn payload(path: &Path) -> io::Result<()> {
    fs::create_dir(path.join("nested"))?;
    fs::write(path.join("nested/payload"), b"verified bytes\0")
}

fn reserve(store: &mut RunStore) -> OwnedAttempt {
    store
        .reserve(
            slot(1),
            RetryAuthorization::FirstAttempt,
            lease("reservation", 100),
            10,
        )
        .unwrap()
}

fn claim(store: &mut RunStore, attempt: &OwnedAttempt) -> OwnedAttempt {
    store
        .begin_finalization(attempt, lease("claim", 100), 15)
        .unwrap()
        .attempt
}

fn seed(store: &mut RunStore, measurement: bool) {
    seed_kind(store, measurement, false, false);
}

#[test]
fn shared_attempts_survive_expiry_while_their_coordinator_owns_the_run() {
    for shared in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut store = if shared {
            RunStore::open_shared(root.path()).unwrap()
        } else {
            RunStore::open_fresh(root.path()).unwrap()
        };
        seed_kind(&mut store, true, true, false);
        let reserved = reserve(&mut store);
        let mut writer = store.reconnect().unwrap();
        let advanced = writer.advance(&reserved, AttemptPhase::Materializing, 200);
        if !shared {
            assert!(matches!(advanced, Err(RunStoreError::StaleAttempt)));
            continue;
        }
        let advanced = advanced.unwrap();
        assert!(matches!(
            writer.advance(&reserved, AttemptPhase::Materializing, 300),
            Err(RunStoreError::StaleAttempt)
        ));
        let owned = writer
            .begin_finalization(&advanced, lease("claim", 400), 310)
            .unwrap()
            .attempt;
        observe(&mut writer, &owned, 410, None);
        // Expire the reservation, claim, and stage during both halves of
        // finalization. Each check must still recognize the same owner.
        let mut timestamps = [420, 600, 800].into_iter();
        let finished = writer
            .publish_finalization(&owned, TerminalOutcome::Accepted, &[], payload, || {
                timestamps.next().unwrap()
            })
            .unwrap();
        assert_eq!(finished.terminal.finished_at_ns, 600);

        let abandoned = writer
            .reserve(
                slot(2),
                RetryAuthorization::FirstAttempt,
                lease("abandoned", 900),
                850,
            )
            .unwrap();
        writer.renew(&abandoned, 1_000, 950).unwrap();
        drop(writer);
        drop(store);
        let mut reopened = RunStore::open_shared(root.path()).unwrap();
        assert!(matches!(
            reopened.advance(&abandoned, AttemptPhase::Materializing, 875),
            Err(RunStoreError::StaleAttempt)
        ));
        assert!(matches!(
            reopened.renew(&abandoned, 950, 875),
            Err(RunStoreError::StaleAttempt)
        ));
        assert!(reopened.recover(|| 999).unwrap().terminals.is_empty());
        let recovered = reopened.recover(|| 1_001).unwrap().terminals;
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, abandoned.id());
        assert!(reopened.slot_progress(slot(1)).unwrap().accepted);
        assert!(reopened.slot_progress(slot(2)).unwrap().interrupted);
    }
}

fn seed_kind(store: &mut RunStore, measurement: bool, streaming: bool, calibration: bool) {
    let tx = store.transaction().unwrap();
    tx.execute(
        "INSERT INTO applicability_decisions VALUES ('decision', 'candidate', 1, '{}')",
        [],
    )
    .unwrap();
    let specification = if calibration {
        r#"{"calibration":{}}"#
    } else {
        "{}"
    };
    tx.execute(
        "INSERT INTO resolved_runs VALUES ('run', 'logical', 'candidate', 'decision', 1, ?1)",
        [specification],
    )
    .unwrap();
    let version = tx
        .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
        .unwrap();
    let buffered = version == 2;
    for index in [1, 2] {
        tx.execute(
            "INSERT INTO attempt_slots VALUES (?1, ?1, 'run', ?3, ?2, '{}')",
            (
                slot(index).to_string(),
                if measurement { "measurement" } else { "warmup" },
                if streaming {
                    "stream"
                } else if buffered {
                    "buffered"
                } else if version == 3 {
                    "fresh_observation"
                } else {
                    "one_shot"
                },
            ),
        )
        .unwrap();
    }
    if version == 3 && !streaming {
        let policy=json!({"metric":"gap","direction":"at_most","threshold":0,"max-observations":2,"max-active-time":"1 ms"}).to_string();
        tx.execute("INSERT INTO fresh_sequences VALUES ('run',0,?1)", [policy])
            .unwrap();
        for index in [1u8, 2] {
            tx.execute(
                "INSERT INTO fresh_members VALUES (?1,'run',0,?2,?3)",
                params![
                    slot(index).to_string(),
                    i64::from(index - 1),
                    json!({"iterations":index}).to_string()
                ],
            )
            .unwrap();
        }
    }
    if measurement {
        tx.execute_batch(
            "INSERT INTO observation_slots VALUES ('observation-slot', 'logical', 'run', '{}')",
        )
        .unwrap();
        tx.execute(
            "INSERT INTO attempt_observation_slots VALUES (?1, 'observation-slot', 'run')",
            [slot(1).to_string()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn observe(
    store: &mut RunStore,
    attempt: &OwnedAttempt,
    now: u64,
    snapshot: Option<&Path>,
) -> String {
    let artifact = store
        .publish_artifact(
            attempt,
            ArtifactKind::Observation,
            |path| {
                if let Some(snapshot) = snapshot {
                    let digest = hash_local_tree(snapshot).map_err(io::Error::other)?;
                    crate::runtime::publication::link_buffered_result(
                        snapshot,
                        &path.join("result"),
                        digest,
                    )
                    .map_err(io::Error::other)
                } else {
                    payload(path)
                }
            },
            || now,
        )
        .unwrap()
        .artifact;
    let id = format!("observation-{}", attempt.retry_index());
    // The orchestrator's record and selection registration must be atomic too.
    let tx = store.transaction().unwrap();
    tx.execute("INSERT INTO observations VALUES (?1, 'observation-slot', ?2, ?3, 1, 'reached', ?4, 'observation', '{}')",
        (&id, attempt.id().to_string(), slot(1).to_string(), &artifact.id)).unwrap();
    let buffered = tx
        .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
        .unwrap()
        == 2;
    if buffered {
        tx.execute("INSERT OR IGNORE INTO observation_slots VALUES ('observation-slot-2','logical-2','run','{}')",[]).unwrap();
        tx.execute("INSERT OR IGNORE INTO attempt_observation_slots VALUES (?1,'observation-slot-2','run')",[slot(1).to_string()]).unwrap();
        tx.execute("INSERT INTO observations VALUES (?1,'observation-slot-2',?2,?3,1,'reached',?4,'observation','{}')",(format!("observation-2-{}",attempt.retry_index()),attempt.id().to_string(),slot(1).to_string(),&artifact.id)).unwrap();
    } else if tx
        .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
        .unwrap()
        != 3
    {
        tx.execute(
            "INSERT OR IGNORE INTO selected_observations VALUES ('observation-slot', ?1, 1, ?2)",
            (&id, now as i64),
        )
        .unwrap();
    }
    let streaming: bool = tx
        .query_row(
            "SELECT kind='stream' FROM attempt_slots WHERE id=?1",
            [attempt.slot().to_string()],
            |r| r.get(0),
        )
        .unwrap();
    if streaming {
        crate::runtime::fault_injection::hit("stream.checkpoint.before_commit");
        tx.execute("INSERT INTO events(attempt_id,occurred_at_ns,kind,payload_json) VALUES (?1,?2,'stream_checkpoint',?3)",params![attempt.id().to_string(),now as i64,json!({"observation_id":id,"sequence":0,"decision":"stop","reason":"fixed_count"}).to_string()]).unwrap();
    }
    tx.commit().unwrap();
    if streaming {
        crate::runtime::fault_injection::hit("stream.checkpoint.after_commit");
    }
    artifact.id
}

fn prepare(root: &Path, scenario: &str) {
    let shared = scenario.starts_with("shared-");
    let scenario = scenario.strip_prefix("shared-").unwrap_or(scenario);
    if scenario.starts_with("initialize") {
        return;
    }
    let mut store = if shared {
        RunStore::open_shared(root)
    } else if scenario.starts_with("fresh-") || scenario.starts_with("stream-") {
        RunStore::open_fresh(root)
    } else if scenario.starts_with("buffered-") {
        RunStore::open_buffered(root)
    } else {
        RunStore::open(root)
    }
    .unwrap();
    seed_kind(
        &mut store,
        !scenario.starts_with("concurrent"),
        scenario.starts_with("stream-"),
        scenario.starts_with("fresh-pilot-"),
    );
    if !scenario.starts_with("recover-") {
        return;
    }
    let mut attempt = reserve(&mut store);
    if scenario == "recover-artifact" {
        // Leave a complete orphan by fencing the final registration on expiry.
        // A live shared coordinator would renew the lease during that check.
        attempt.shared_lease = None;
        let mut times = [20, 100].into_iter();
        assert!(
            store
                .publish_artifact(&attempt, ArtifactKind::Dataset, payload, || times
                    .next()
                    .unwrap())
                .is_err()
        );
        return;
    }
    let observation = observe(&mut store, &attempt, 11, None);
    let mut attempt = claim(&mut store, &attempt);
    if scenario == "recover-interrupted" {
        assert!(
            store
                .publish_artifact(
                    &attempt,
                    ArtifactKind::Other,
                    |path| {
                        payload(path)?;
                        Err(io::Error::other("interrupted population"))
                    },
                    || 20
                )
                .is_err()
        );
    } else {
        attempt.shared_lease = None;
        let mut times = [20, 20, 100].into_iter();
        assert!(
            store
                .publish_finalization(
                    &attempt,
                    TerminalOutcome::Accepted,
                    &[("observation".into(), observation)],
                    payload,
                    || times.next().unwrap()
                )
                .is_err()
        );
    }
}

fn publish(store: &mut RunStore, scenario: &str) {
    let fresh = scenario.starts_with("fresh-");
    let buffered = scenario.starts_with("buffered-");
    let streaming = scenario.starts_with("stream-");
    let scenario = scenario
        .strip_prefix("buffered-")
        .or_else(|| scenario.strip_prefix("fresh-pilot-"))
        .or_else(|| scenario.strip_prefix("fresh-"))
        .or_else(|| scenario.strip_prefix("stream-"))
        .unwrap_or(scenario);
    let mut attempt = reserve(store);
    if fresh {
        store.reserve_fresh_time(&attempt, None, 10).unwrap();
    }
    if scenario == "accepted" {
        for (offset, phase) in [
            AttemptPhase::Materializing,
            AttemptPhase::Starting,
            AttemptPhase::Preparing,
            AttemptPhase::Executing,
            AttemptPhase::Checkpointing,
            AttemptPhase::Validating,
            AttemptPhase::Evaluating,
        ]
        .into_iter()
        .enumerate()
        {
            attempt = store.advance(&attempt, phase, 11 + offset as u64).unwrap();
        }
        store.renew(&attempt, 120, 18).unwrap();
    }
    let dependency = store
        .publish_artifact(&attempt, ArtifactKind::Dataset, payload, || 20)
        .unwrap();
    // Exercise the no-replace collision and independent synchronization path.
    store
        .publish_artifact(&attempt, ArtifactKind::Dataset, payload, || 21)
        .unwrap();
    let snapshot = buffered.then(|| {
        store
            .root()
            .join(&dependency.artifact.relative_path)
            .join("nested")
    });
    let observation = observe(store, &attempt, 22, snapshot.as_deref());
    if streaming {
        // Recovery must not infer delivery or acknowledgment from the saved decision.
        crate::runtime::fault_injection::hit("stream.decision.before_send");
        crate::runtime::fault_injection::hit("stream.decision.after_receive");
    }
    if fresh {
        store
            .record_fresh_time(
                &attempt,
                if scenario == "censored" {
                    1_000_000
                } else {
                    25
                },
                22,
            )
            .unwrap();
    }
    let outcome = match scenario {
        "accepted" => TerminalOutcome::Accepted,
        "censored" => TerminalOutcome::Censored {
            reason: "bound".into(),
        },
        "superseded" => TerminalOutcome::Superseded,
        "failed" => TerminalOutcome::Failed {
            code: "injected_failure".into(),
            details: CanonicalValue::try_from(json!({})).unwrap(),
        },
        _ => panic!("unknown scenario {scenario}"),
    };
    let attempt = if scenario == "accepted" {
        claim(store, &attempt)
    } else {
        store
            .advance(&attempt, AttemptPhase::Finalizing, 23)
            .unwrap()
    };
    store
        .publish_finalization(
            &attempt,
            outcome,
            &[
                ("dataset".into(), dependency.artifact.id),
                ("observation".into(), observation),
            ],
            payload,
            || 25,
        )
        .unwrap();
}

fn command(root: &Path, scenario: &str, trace: &Path, target: usize) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "runtime::run_store::fault_tests::crash_child",
            "--nocapture",
        ])
        .env("METEWAND_FAULT_ROOT", root)
        .env("METEWAND_FAULT_SCENARIO", scenario)
        .env("METEWAND_FAULT_TRACE", trace)
        .env("METEWAND_FAULT_TARGET", target.to_string());
    command
}

#[test]
fn crash_child() {
    let Some(root) = std::env::var_os("METEWAND_FAULT_ROOT") else {
        return;
    };
    let scenario = std::env::var("METEWAND_FAULT_SCENARIO").unwrap();
    let shared = scenario.starts_with("shared-");
    let scenario = scenario.strip_prefix("shared-").unwrap_or(&scenario);
    let trace = File::create(std::env::var_os("METEWAND_FAULT_TRACE").unwrap()).unwrap();
    let target = std::env::var("METEWAND_FAULT_TARGET")
        .unwrap()
        .parse()
        .unwrap();
    if scenario.starts_with("initialize") {
        arm(trace, target);
        if shared {
            RunStore::open_shared(Path::new(&root)).unwrap();
        } else if scenario == "initialize-fresh" {
            RunStore::open_fresh(Path::new(&root)).unwrap();
        } else if scenario == "initialize-buffered" {
            RunStore::open_buffered(Path::new(&root)).unwrap();
        } else {
            RunStore::open(Path::new(&root)).unwrap();
        }
        return;
    }
    let mut store = RunStore::open(Path::new(&root)).unwrap();
    arm(trace, target);
    if scenario.starts_with("recover-") {
        store.recover(|| 200).unwrap();
    } else if let Some(index) = scenario.strip_prefix("concurrent-") {
        let index: u8 = index.parse().unwrap();
        let attempt = store
            .reserve(
                slot(index),
                RetryAuthorization::FirstAttempt,
                lease(&format!("writer-{index}"), 100),
                10,
            )
            .unwrap();
        store
            .publish_artifact(
                &attempt,
                ArtifactKind::Dataset,
                |path| {
                    payload(path)?;
                    let root = Path::new(&root);
                    fs::write(root.join(format!("ready-{index}")), b"")?;
                    wait_for(&root.join(format!("go-{index}")));
                    Ok(())
                },
                || 20,
            )
            .unwrap();
    } else {
        publish(&mut store, scenario);
    }
}

fn run(root: &Path, scenario: &str, target: usize) -> (Output, Vec<String>) {
    let trace = tempfile::NamedTempFile::new().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let output = command(root, scenario, trace.path(), target)
        .env("TMPDIR", scratch.path())
        .env("TMP", scratch.path())
        .env("TEMP", scratch.path())
        .output()
        .unwrap();
    let boundaries = fs::read_to_string(trace.path())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (output, boundaries)
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn selections(db: &Connection) -> Vec<(String, String, i64)> {
    db.prepare("SELECT slot_id, observation_id, selected_at_ns FROM selected_observations ORDER BY slot_id").unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn published_successes(root: &Path) -> BTreeSet<String> {
    let mut successes = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(root.join("artifacts")) {
        for entry in entries {
            let path = entry.unwrap().path();
            if !path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("attempt-")
            {
                continue;
            }
            verify_finalized_directory(&path).unwrap();
            let document: Value =
                serde_json::from_slice(&fs::read(path.join("outcome.json")).unwrap()).unwrap();
            if document["state"] == "accepted" {
                successes.insert(document["attempt_id"].as_str().unwrap().to_owned());
            }
        }
    }
    successes
}

fn assert_terminal_artifacts(root: &Path, db: &Connection, successes: &BTreeSet<String>) {
    let mut query = db
        .prepare("SELECT relative_path, content_sha256, manifest_sha256 FROM artifacts")
        .unwrap();
    let rows = query
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap();
    for row in rows {
        let (relative, content, manifest) = row.unwrap();
        let directory = root.join(relative);
        let Some(manifest) = manifest else {
            assert_eq!(
                crate::core::materialization::hex(crate::core::records::ContentDigest::new(
                    Sha256::digest(fs::read(directory).unwrap()).into()
                )),
                content,
            );
            continue;
        };
        verify_finalized_directory(&directory).unwrap();
        assert_eq!(
            Sha256::digest(fs::read(directory.join("manifest.json")).unwrap())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            manifest
        );
        assert_eq!(
            hash_local_tree(&directory)
                .unwrap()
                .bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            content
        );
    }
    let mut query = db.prepare("SELECT a.id, a.state, a.finished_at_ns, r.relative_path FROM attempts a JOIN artifacts r ON r.id = a.final_artifact_id WHERE a.finished_at_ns IS NOT NULL").unwrap();
    let rows = query
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap();
    for row in rows {
        let (id, state, finished, relative) = row.unwrap();
        let directory = root.join(relative);
        let document: Value =
            serde_json::from_slice(&fs::read(directory.join("outcome.json")).unwrap()).unwrap();
        assert_eq!(document["attempt_id"], id);
        assert_eq!(document["state"], state);
        assert_eq!(document["finished_at_ns"], finished.to_string());
        if state == "accepted" {
            assert!(successes.contains(&id), "accepted unpublished attempt {id}");
        }
    }
}

fn audit(root: &Path, scenario: &str) {
    let shared = scenario.starts_with("shared-");
    let scenario = scenario.strip_prefix("shared-").unwrap_or(scenario);
    let mut store = if shared {
        RunStore::open_shared(root)
    } else {
        RunStore::open(root)
    }
    .unwrap();
    if scenario.starts_with("initialize") {
        seed(&mut store, true);
    }
    let successes = published_successes(root);
    let before_selections = selections(&store.connection);
    let accepted_before = count_where(&store.connection, "state = 'accepted'");
    store.recover(|| 200).unwrap();
    if store
        .connection
        .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
        .unwrap()
        >= 2
    {
        let after = selections(&store.connection);
        assert!(
            before_selections
                .iter()
                .all(|selection| after.contains(selection))
        );
        let invalid:i64=store.connection.query_row("SELECT count(*) FROM selected_observations s JOIN observations o ON o.id=s.observation_id JOIN attempts a ON a.id=o.producing_attempt_id WHERE a.state!='accepted'",[],|r|r.get(0)).unwrap();
        assert_eq!(
            invalid, 0,
            "buffered selection must commit with its accepted attempt"
        );
    } else {
        assert_eq!(selections(&store.connection), before_selections);
    }
    let accepted = count_where(&store.connection, "state = 'accepted'");
    assert!(accepted >= accepted_before);
    assert!(accepted <= 1);
    let accepted_ids: BTreeSet<String> = store
        .connection
        .prepare("SELECT id FROM attempts WHERE state = 'accepted'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        accepted_ids, successes,
        "recovery must import every verified claimed success"
    );
    assert_eq!(count_where(&store.connection, "finished_at_ns IS NULL"), 0);
    assert_eq!(count(&store.connection, "finalization_claims"), 0);
    assert_eq!(
        store
            .connection
            .query_row(
                "SELECT count(*) FROM leases WHERE released_at_ns IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_terminal_artifacts(root, &store.connection, &successes);
    let mut tables = vec![
        "events",
        "attempt_transitions",
        "attempts",
        "artifacts",
        "attempt_artifacts",
        "leases",
        "observations",
        "selected_observations",
    ];
    if super::fresh::supported(&store.connection).unwrap()
        && count(&store.connection, "fresh_sequences") > 0
    {
        tables.extend([
            "fresh_sequences",
            "fresh_members",
            "fresh_budget",
            "fresh_dispositions",
        ]);
        let progress = store.fresh_progress().unwrap();
        assert_eq!(progress.len(), 1);
        assert!(progress[0].consumed_time_ns <= 1_000_000);
        if !successes.is_empty() {
            assert_eq!(progress[0].status, "accepted");
            let skipped: i64 = store
                .connection
                .query_row(
                    "SELECT count(*) FROM fresh_dispositions WHERE reason='skipped_target_reached'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(skipped, 1);
        }
        let unknown: i64 = store
            .connection
            .query_row(
                "SELECT count(*) FROM fresh_budget WHERE charged_ns IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if unknown > 0 {
            assert_eq!(progress[0].conservative_time_ns, 1_000_000);
            assert_eq!(progress[0].status, "censored");
        }
    }
    let before: Vec<_> = tables
        .iter()
        .map(|table| count(&store.connection, table))
        .collect();
    let report = store.recover(|| 201).unwrap();
    assert!(report.terminals.is_empty());
    assert!(report.imported_artifacts.is_empty());
    assert!(report.quarantined_stages.is_empty());
    assert!(report.busy_stages.is_empty());
    assert_eq!(
        tables
            .iter()
            .map(|table| count(&store.connection, table))
            .collect::<Vec<_>>(),
        before
    );
    assert_eq!(
        store
            .connection
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(
        !store
            .connection
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert!(fs::read_dir(root.join("artifacts")).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .starts_with(".staging-")
    }));

    // Resume uses the next authorized retry and cannot displace a selection.
    let next: Option<i64> = store
        .connection
        .query_row("SELECT max(retry_index) FROM attempts", [], |r| r.get(0))
        .unwrap();
    let authorization = next.map_or(RetryAuthorization::FirstAttempt, |n| {
        RetryAuthorization::Retry {
            next_index: n as u64 + 1,
            max_index: n as u64 + 1,
        }
    });
    let reservation = store.reserve(slot(1), authorization, lease("resume", 400), 210);
    let stopped = super::fresh::supported(&store.connection).unwrap()
        && matches!(reservation, Err(RunStoreError::SatisfiedSlot));
    if accepted == 1 || stopped {
        assert!(matches!(reservation, Err(RunStoreError::SatisfiedSlot)));
    } else {
        let attempt = reservation.unwrap();
        let observation = observe(&mut store, &attempt, 220, None);
        let attempt = store
            .begin_finalization(&attempt, lease("resume-claim", 400), 230)
            .unwrap()
            .attempt;
        store
            .publish_finalization(
                &attempt,
                TerminalOutcome::Accepted,
                &[("observation".into(), observation)],
                payload,
                || 240,
            )
            .unwrap();
    }
    assert_eq!(
        count_where(&store.connection, "state = 'accepted'"),
        if stopped { accepted } else { 1 }
    );
    for selected in before_selections {
        assert!(selections(&store.connection).contains(&selected));
    }
}

fn count_where(db: &Connection, condition: &str) -> i64 {
    db.query_row(
        &format!("SELECT count(*) FROM attempts WHERE {condition}"),
        [],
        |r| r.get(0),
    )
    .unwrap()
}

fn campaign(scenario: &str, shard: usize, shard_count: usize) -> BTreeSet<String> {
    let fixture = tempfile::tempdir().unwrap();
    prepare(fixture.path(), scenario);
    let baseline = tempfile::tempdir().unwrap();
    copy_fixture(fixture.path(), baseline.path());
    let (output, boundaries) = run(baseline.path(), scenario, 0);
    assert!(output.status.success(), "{scenario}: {output:?}");
    assert!(!boundaries.is_empty(), "no crash points in {scenario}");
    if scenario.starts_with("initialize") {
        let version = if scenario == "initialize-fresh" {
            3
        } else if scenario == "initialize-buffered" {
            2
        } else {
            1
        };
        for phase in ["before", "after"] {
            assert!(
                boundaries.contains(&format!(
                    "database.{phase} PRAGMA user_version = {version};"
                )),
                "leading SQL comments must not hide the schema version write"
            );
        }
    }
    audit(baseline.path(), scenario);
    // Every shard checks the baseline. Together they replay each boundary once.
    let targets = (shard..boundaries.len())
        .step_by(shard_count)
        .map(|index| index + 1);
    let replayed = targets.len();
    for target in targets {
        let root = tempfile::tempdir().unwrap();
        copy_fixture(fixture.path(), root.path());
        let (output, observed) = run(root.path(), scenario, target);
        assert_eq!(
            output.status.code(),
            Some(86),
            "{scenario} boundary {target} {}: {output:?}",
            boundaries[target - 1]
        );
        assert_eq!(
            observed,
            boundaries[..target],
            "{scenario} boundary {target}"
        );
        audit(root.path(), scenario);
    }
    eprintln!(
        "{scenario}: verified {replayed} of {} crash boundaries",
        boundaries.len()
    );
    boundaries
        .iter()
        .map(|label| label.split_whitespace().next().unwrap().to_owned())
        .collect()
}

fn copy_fixture(source: &Path, destination: &Path) {
    // A closed store has no live WAL writer or kernel lease. Preserve its
    // generated staging names so every crash replay uses the same ordering.
    let mut entries = fs::read_dir(source)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_fixture(&entry.path(), &target);
        } else {
            assert!(entry.file_type().unwrap().is_file());
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn campaign_child() {
    let Ok(scenario) = std::env::var("METEWAND_CAMPAIGN_SCENARIO") else {
        return;
    };
    let shard = std::env::var("METEWAND_CAMPAIGN_SHARD").map_or(0, |value| {
        value.parse::<usize>().expect("invalid shard index")
    });
    let shard_count = std::env::var("METEWAND_CAMPAIGN_SHARD_COUNT").map_or(1, |value| {
        value.parse::<usize>().expect("invalid shard count")
    });
    assert!(shard < shard_count, "shard index must be below shard count");
    let covered = campaign(&scenario, shard, shard_count);
    fs::write(
        std::env::var_os("METEWAND_CAMPAIGN_COVERAGE").unwrap(),
        serde_json::to_vec(&covered).unwrap(),
    )
    .unwrap();
}

#[test]
#[ignore = "exhaustive crash campaign; see CONTRIBUTING.md#crash-conformance"]
fn every_durability_boundary_survives_process_death_and_resume() {
    let scenarios = [
        "shared-initialize",
        "shared-fresh-accepted",
        "shared-fresh-censored",
        "shared-fresh-failed",
        "shared-stream-accepted",
        "shared-stream-censored",
        "shared-stream-failed",
        "shared-recover-interrupted",
        "shared-recover-orphan",
        "shared-recover-artifact",
        "initialize",
        "initialize-buffered",
        "initialize-fresh",
        "fresh-accepted",
        "fresh-censored",
        "fresh-failed",
        "buffered-accepted",
        "buffered-censored",
        "stream-accepted",
        "stream-censored",
        "stream-failed",
        "accepted",
        "censored",
        "superseded",
        "failed",
        "recover-interrupted",
        "recover-orphan",
        "recover-artifact",
    ];
    // Separate processes prevent probe forks from inheriting locks held by
    // another campaign while allowing independent filesystem syncs to overlap.
    let covered: BTreeSet<String> = thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|worker| {
                let scenarios = &scenarios;
                scope.spawn(move || {
                    let mut covered = BTreeSet::new();
                    for scenario in scenarios.iter().skip(worker).step_by(4) {
                        let coverage = tempfile::NamedTempFile::new().unwrap();
                        let output = Command::new(std::env::current_exe().unwrap())
                            .args([
                                "--exact",
                                "runtime::run_store::fault_tests::campaign_child",
                                "--nocapture",
                            ])
                            .env("METEWAND_CAMPAIGN_SCENARIO", scenario)
                            .env("METEWAND_CAMPAIGN_COVERAGE", coverage.path())
                            .output()
                            .unwrap();
                        assert!(output.status.success(), "{scenario}: {output:?}");
                        eprint!("{}", String::from_utf8_lossy(&output.stderr));
                        covered.extend(
                            serde_json::from_slice::<BTreeSet<String>>(
                                &fs::read(coverage.path()).unwrap(),
                            )
                            .unwrap(),
                        );
                    }
                    covered
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    for kind in [
        "database.open.before",
        "database.open.after",
        "database.before",
        "database.after",
        "file_sync.before",
        "file_sync.after",
        #[cfg(unix)]
        "directory_sync.before",
        #[cfg(unix)]
        "directory_sync.after",
        #[cfg(windows)]
        "namespace_change.before",
        #[cfg(windows)]
        "namespace_change.after",
        "rename.before",
        "rename.after",
        "finalization.before",
        "finalization.after",
        "shared.publish.before",
        "shared.publish.after",
        "shared.local_commit.before",
        "shared.local_commit.after",
        "finalization.outcome.before",
        "finalization.outcome.after",
        "finalization.projection.before",
        "finalization.projection.after",
    ] {
        assert!(covered.contains(kind), "missing {kind}");
    }
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn wait_child(mut child: Child, expected: i32) {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(
                status.code(),
                Some(expected),
                "publisher exited with {status}"
            );
            return;
        }
        if start.elapsed() > Duration::from_secs(15) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("publisher failed to finish");
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn concurrent_processes_converge_even_when_a_publisher_dies_after_rename() {
    let mut crash_boundary = 0;
    for crash in [false, true] {
        let root = tempfile::tempdir().unwrap();
        prepare(root.path(), "concurrent-1");
        let traces: Vec<_> = (0..2)
            .map(|_| tempfile::NamedTempFile::new().unwrap())
            .collect();
        let children: Vec<_> = (1..=2)
            .map(|index| {
                let child = command(
                    root.path(),
                    &format!("concurrent-{index}"),
                    traces[index - 1].path(),
                    if crash && index == 1 {
                        crash_boundary
                    } else {
                        0
                    },
                )
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
                // Serialize store opening while keeping both publishers staged
                // at the barrier before either can rename its artifact.
                wait_for(&root.path().join(format!("ready-{index}")));
                child
            })
            .collect();
        fs::write(root.path().join("go-1"), b"").unwrap();
        if !crash {
            fs::write(root.path().join("go-2"), b"").unwrap();
        }
        for (index, child) in children.into_iter().enumerate() {
            wait_child(child, if crash && index == 0 { 86 } else { 0 });
            if crash && index == 0 {
                // The first writer must win and die before parent sync, so the
                // survivor exercises reuse of that unsynchronized publication.
                fs::write(root.path().join("go-2"), b"").unwrap();
            }
        }
        let trace = fs::read_to_string(traces[0].path()).unwrap();
        if !crash {
            crash_boundary = trace
                .lines()
                .position(|label| label == "rename.after")
                .unwrap()
                + 1;
        } else {
            assert_eq!(trace.lines().count(), crash_boundary);
            assert_eq!(trace.lines().last(), Some("rename.after"));
        }
        let mut store = RunStore::open(root.path()).unwrap();
        assert_eq!(count(&store.connection, "artifacts"), 1);
        assert_eq!(
            count(&store.connection, "leased_artifacts"),
            if crash { 1 } else { 2 }
        );
        let relative: String = store
            .connection
            .query_row("SELECT relative_path FROM artifacts", [], |r| r.get(0))
            .unwrap();
        let directory: PathBuf = root.path().join(relative);
        verify_finalized_directory(&directory).unwrap();
        assert_eq!(
            fs::read(directory.join("nested/payload")).unwrap(),
            b"verified bytes\0"
        );
        let visible = fs::read_dir(root.path().join("artifacts"))
            .unwrap()
            .filter(|entry| {
                !entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .starts_with('.')
            })
            .count();
        assert_eq!(visible, 1);
        if crash {
            store.recover(|| 200).unwrap();
            verify_finalized_directory(&directory).unwrap();
            assert_eq!(count_where(&store.connection, "state = 'accepted'"), 0);
            assert_eq!(count_where(&store.connection, "finished_at_ns IS NULL"), 0);
        } else {
            assert_eq!(
                fs::read_dir(root.path().join("artifacts")).unwrap().count(),
                1
            );
        }
    }
}

#[test]
fn buffered_selection_commits_with_the_terminal_attempt_and_survives_recovery() {
    let fixture = tempfile::tempdir().unwrap();
    prepare(fixture.path(), "buffered-accepted");
    let baseline = tempfile::tempdir().unwrap();
    copy_fixture(fixture.path(), baseline.path());
    let (output, boundaries) = run(baseline.path(), "buffered-accepted", 0);
    assert!(output.status.success(), "{output:?}");
    for boundary in [
        "finalization.outcome.after",
        "finalization.projection.before",
        "finalization.after",
    ] {
        let target = boundaries.iter().position(|p| p == boundary).unwrap() + 1;
        let root = tempfile::tempdir().unwrap();
        copy_fixture(fixture.path(), root.path());
        let (output, _) = run(root.path(), "buffered-accepted", target);
        assert_eq!(output.status.code(), Some(86));
        audit(root.path(), "buffered-accepted");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let dirs = fs::read_dir(root.path().join("artifacts")).unwrap();
            let payloads = dirs
                .map(|entry| entry.unwrap().path())
                .flat_map(|path| [path.join("nested/payload"), path.join("result/payload")])
                .filter(|path| path.is_file())
                .collect::<Vec<_>>();
            assert!(payloads.iter().any(|path| path.ends_with("result/payload")));
            assert!(
                payloads
                    .iter()
                    .filter(|path| path.ends_with("result/payload"))
                    .all(|path| fs::metadata(path).unwrap().nlink() == 2)
            );
        }
    }
}

#[test]
fn fresh_sequence_budget_and_target_survive_publication_crashes() {
    for scenario in ["fresh-accepted", "fresh-censored"] {
        let fixture = tempfile::tempdir().unwrap();
        prepare(fixture.path(), scenario);
        let baseline = tempfile::tempdir().unwrap();
        copy_fixture(fixture.path(), baseline.path());
        let (output, boundaries) = run(baseline.path(), scenario, 0);
        assert!(output.status.success(), "{output:?}");
        audit(baseline.path(), scenario);
        for needle in [
            "rename.after",
            "INSERT INTO artifacts VALUES",
            "INSERT INTO fresh_budget",
            "UPDATE fresh_budget",
            "INSERT INTO fresh_dispositions",
            "finalization.projection.after",
        ] {
            let target = boundaries.iter().position(|b| b.contains(needle)).unwrap() + 1;
            let root = tempfile::tempdir().unwrap();
            copy_fixture(fixture.path(), root.path());
            let (output, _) = run(root.path(), scenario, target);
            assert!(!output.status.success());
            audit(root.path(), scenario);
        }
    }
}

#[test]
fn interrupted_fresh_pilot_releases_its_reservation_on_recovery() {
    for scenario in ["fresh-pilot-accepted", "shared-fresh-pilot-accepted"] {
        let baseline = tempfile::tempdir().unwrap();
        prepare(baseline.path(), scenario);
        let (output, boundaries) = run(baseline.path(), scenario, 0);
        assert!(output.status.success(), "{output:?}");
        let charge_update = boundaries
            .iter()
            .position(|event| event.starts_with("database.before UPDATE fresh_budget"))
            .unwrap();
        let charge_commit = boundaries
            .iter()
            .enumerate()
            .skip(charge_update)
            .find(|(_, event)| *event == "database.after COMMIT")
            .unwrap()
            .0;
        for (boundary, saved_charge) in [(charge_update, None), (charge_commit, Some(25))] {
            let root = tempfile::tempdir().unwrap();
            prepare(root.path(), scenario);
            let (output, _) = run(root.path(), scenario, boundary + 1);
            assert_eq!(output.status.code(), Some(86), "{output:?}");
            let mut store = RunStore::open(root.path()).unwrap();
            store.recover(|| 200).unwrap();
            let charge: Option<i64> = store
                .connection
                .query_row("SELECT charged_ns FROM fresh_budget", [], |row| row.get(0))
                .unwrap();
            assert_eq!(charge, saved_charge);
            let progress = super::fresh::progress(&store.connection).unwrap().remove(0);
            assert_eq!(progress.consumed_time_ns, 0);
            assert_eq!(progress.conservative_time_ns, 0);
            assert_eq!(progress.status, "partial");
            assert!(store.slot_progress(slot(1)).unwrap().interrupted);
            let retry = store
                .reserve(
                    slot(1),
                    RetryAuthorization::Next { retry: false },
                    lease("retry", 400),
                    300,
                )
                .unwrap();
            assert_eq!(
                store.reserve_fresh_time(&retry, None, 300).unwrap(),
                Some(1_000_000)
            );
            store.record_fresh_time(&retry, 50, 301).unwrap();
            let retry = store
                .advance(&retry, AttemptPhase::Finalizing, 302)
                .unwrap();
            store
                .publish_finalization(
                    &retry,
                    TerminalOutcome::Censored {
                        reason: "test".into(),
                    },
                    &[],
                    payload,
                    || 303,
                )
                .unwrap();
            assert_eq!(
                super::fresh::prefix_time(&store.connection, &slot(1).to_string()).unwrap(),
                50
            );
        }
    }
}

#[test]
fn fresh_recovery_accepts_inline_and_referenced_orphans() {
    for inline in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut store = RunStore::open_fresh(root.path()).unwrap();
        seed(&mut store, true);
        let attempt = reserve(&mut store);
        store.reserve_fresh_time(&attempt, None, 10).unwrap();
        store.record_fresh_time(&attempt, 25, 11).unwrap();
        let observation = observe(&mut store, &attempt, 12, None);
        let attempt = claim(&mut store, &attempt);
        let mut references = vec![("observation".into(), observation)];
        if !inline {
            references.extend(
                super::fresh::membership_reference(&store.connection, &attempt.slot().to_string())
                    .unwrap(),
            );
        }
        let tx = store.transaction().unwrap();
        let document = super::publisher::build_outcome_document(
            &tx,
            &attempt,
            &TerminalOutcome::Accepted,
            &references,
            20,
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            document.as_json()["coordination"]["fresh"]["members"].is_array(),
            inline
        );
        let staged = tempfile::tempdir_in(root.path()).unwrap();
        fs::write(
            staged.path().join("outcome.json"),
            document.to_canonical_bytes().unwrap(),
        )
        .unwrap();
        crate::runtime::publication::prepare_directory(staged.path()).unwrap();
        let digest = crate::core::materialization::hex(hash_local_tree(staged.path()).unwrap());
        crate::runtime::publication::publish_prepared_directory(
            staged.path(),
            &root.path().join(format!("artifacts/attempt-{digest}")),
        )
        .unwrap();
        drop(store);
        audit(root.path(), "fresh-accepted");
    }
}

#[test]
fn fresh_time_reservation_refunds_only_on_terminal_commit() {
    let root = tempfile::tempdir().unwrap();
    let mut store = RunStore::open_fresh(root.path()).unwrap();
    seed(&mut store, true);
    let attempt = reserve(&mut store);
    assert_eq!(
        store.reserve_fresh_time(&attempt, None, 10).unwrap(),
        Some(1_000_000)
    );
    store.record_fresh_time(&attempt, 25, 11).unwrap();
    let progress = store.fresh_progress().unwrap().remove(0);
    assert_eq!(progress.consumed_time_ns, 1_000_000);
    assert_eq!(progress.conservative_time_ns, 999_975);
    assert!(matches!(
        store.reserve(
            slot(2),
            RetryAuthorization::FirstAttempt,
            lease("competing", 100),
            11
        ),
        Err(RunStoreError::SequenceBusy)
    ));
    let attempt = store
        .advance(&attempt, AttemptPhase::Finalizing, 12)
        .unwrap();
    store
        .publish_finalization(
            &attempt,
            TerminalOutcome::Failed {
                code: "failed_point".into(),
                details: CanonicalValue::try_from(json!({})).unwrap(),
            },
            &[],
            payload,
            || 20,
        )
        .unwrap();
    drop(store);
    let mut store = RunStore::open(root.path()).unwrap();
    let progress = store.fresh_progress().unwrap().remove(0);
    assert_eq!(progress.consumed_time_ns, 25);
    assert_eq!(progress.conservative_time_ns, 0);
    let second = store
        .reserve(
            slot(2),
            RetryAuthorization::FirstAttempt,
            lease("second", 100),
            30,
        )
        .unwrap();
    assert_eq!(
        store.reserve_fresh_time(&second, None, 30).unwrap(),
        Some(999_975)
    );
    store.recover(|| 200).unwrap();
    let progress = store.fresh_progress().unwrap().remove(0);
    assert_eq!(progress.status, "censored");
    assert_eq!(progress.consumed_time_ns, 1_000_000);
    assert_eq!(progress.conservative_time_ns, 999_975);
    assert!(store.recover(|| 201).unwrap().terminals.is_empty());
}

#[test]
fn streaming_publication_and_decisions_survive_process_death_without_splicing() {
    let fixture = tempfile::tempdir().unwrap();
    prepare(fixture.path(), "stream-accepted");
    let baseline = tempfile::tempdir().unwrap();
    copy_fixture(fixture.path(), baseline.path());
    let (output, boundaries) = run(baseline.path(), "stream-accepted", 0);
    assert!(output.status.success(), "{output:?}");
    for boundary in [
        "stream.checkpoint.before_commit",
        "stream.checkpoint.after_commit",
        "stream.decision.before_send",
        "stream.decision.after_receive",
        "finalization.outcome.after",
        "finalization.projection.before",
        "finalization.after",
    ] {
        let target = boundaries.iter().position(|p| p == boundary).unwrap() + 1;
        let root = tempfile::tempdir().unwrap();
        copy_fixture(fixture.path(), root.path());
        let (output, _) = run(root.path(), "stream-accepted", target);
        assert_eq!(output.status.code(), Some(86), "{boundary}: {output:?}");
        audit(root.path(), "stream-accepted");
        let store = RunStore::open(root.path()).unwrap();
        let producers:i64 = store.connection.query_row("SELECT count(DISTINCT o.producing_attempt_id) FROM selected_observations s JOIN observations o ON o.id=s.observation_id",[],|r|r.get(0)).unwrap();
        assert_eq!(producers, 1);
    }
}

#[test]
fn shared_publication_survives_loss_of_scratch_at_commit_and_stream_boundaries() {
    for scenario in ["shared-fresh-accepted", "shared-stream-accepted"] {
        let fixture = tempfile::tempdir().unwrap();
        prepare(fixture.path(), scenario);
        let baseline = tempfile::tempdir().unwrap();
        copy_fixture(fixture.path(), baseline.path());
        let (output, boundaries) = run(baseline.path(), scenario, 0);
        assert!(output.status.success(), "{scenario}: {output:?}");
        let mut targets = Vec::new();
        for needle in [
            "rename.after",
            "shared.publish.before",
            "shared.publish.after",
            "shared.local_commit.before",
            "shared.local_commit.after",
            "finalization.projection.after",
            "finalization.after",
        ] {
            targets.push(boundaries.iter().rposition(|p| p == needle).unwrap() + 1);
        }
        let checkpoint_published = if scenario.contains("stream") {
            let checkpoint = boundaries
                .iter()
                .position(|p| p == "stream.checkpoint.before_commit")
                .unwrap();
            let published = checkpoint
                + boundaries[checkpoint..]
                    .iter()
                    .position(|p| p == "shared.publish.after")
                    .unwrap();
            targets.push(published + 1);
            targets.push(published + 2);
            Some(published + 1)
        } else {
            None
        };
        if scenario.contains("stream") {
            for needle in [
                "stream.checkpoint.before_commit",
                "stream.checkpoint.after_commit",
                "stream.decision.before_send",
            ] {
                targets.push(boundaries.iter().position(|p| p == needle).unwrap() + 1);
            }
        } else {
            for needle in ["INSERT INTO fresh_budget", "UPDATE fresh_budget"] {
                targets.push(boundaries.iter().position(|p| p.contains(needle)).unwrap() + 1);
            }
        }
        for target in targets {
            let root = tempfile::tempdir().unwrap();
            copy_fixture(fixture.path(), root.path());
            let (output, _) = run(root.path(), scenario, target);
            assert_eq!(
                output.status.code(),
                Some(86),
                "{scenario} {}: {output:?}",
                boundaries[target - 1]
            );
            assert!(!root.path().join("run.sqlite3").exists());
            if checkpoint_published.is_some_and(|commit| target >= commit) {
                let store = RunStore::open(root.path()).unwrap();
                assert_eq!(count(&store.connection, "observations"), 1);
                assert_eq!(
                    store
                        .connection
                        .query_row(
                            "SELECT count(*) FROM events WHERE kind='stream_checkpoint'",
                            [],
                            |r| r.get::<_, i64>(0)
                        )
                        .unwrap(),
                    1
                );
                let accepted = count_where(&store.connection, "state='accepted'");
                if accepted == 0 {
                    assert!(
                        selections(&store.connection).is_empty(),
                        "a saved checkpoint must not imply terminal acceptance"
                    );
                }
            }
            audit(root.path(), scenario);
        }
    }
}

#[test]
fn orphan_verification_allows_another_attempt_to_renew_its_lease() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::cell::RefCell;

    thread_local! {
        static RENEW: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    let root = tempfile::tempdir().unwrap();
    let mut store = RunStore::open(root.path()).unwrap();
    seed(&mut store, false);
    let attempt = reserve(&mut store);
    let dependency = store
        .publish_artifact(&attempt, ArtifactKind::Dataset, payload, || 11)
        .unwrap()
        .artifact;
    let attempt = claim(&mut store, &attempt);
    let mut times = [20, 21, 100].into_iter();
    assert!(
        store
            .publish_finalization(
                &attempt,
                TerminalOutcome::Accepted,
                &[("dataset".into(), dependency.id)],
                payload,
                || times.next().unwrap(),
            )
            .is_err()
    );

    let live = store
        .reserve(
            slot(2),
            RetryAuthorization::FirstAttempt,
            lease("live-reservation", 200),
            30,
        )
        .unwrap();
    let mut heartbeat = store.reconnect().unwrap();
    heartbeat.connection.busy_timeout(Duration::ZERO).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    RENEW.with_borrow_mut(|renew| {
        *renew = Some(Box::new(move || {
            sender.send(heartbeat.renew(&live, 300, 100)).unwrap();
        }));
    });
    // Renew from a second connection as recovery reads the dependency metadata,
    // before it hashes the bytes. This deterministically exposes a writer lock.
    store
        .connection
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(statement, _) = event
                    && statement
                        .sql()
                        .starts_with("SELECT relative_path, content_sha256")
                {
                    RENEW.with_borrow_mut(|renew| {
                        if let Some(renew) = renew.take() {
                            renew();
                        }
                    });
                }
            }),
        )
        .unwrap();

    let report = store.recover(|| 100).unwrap();
    receiver
        .try_recv()
        .expect("recovery checked the dependency")
        .expect("orphan verification must allow concurrent lease renewal");
    assert_eq!(report.terminals.len(), 1);
    assert!(matches!(
        report.terminals[0].outcome,
        TerminalOutcome::Accepted
    ));
    assert_eq!(
        store
            .connection
            .query_row(
                "SELECT expires_at_ns FROM leases WHERE id='live-reservation'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        300
    );
}
