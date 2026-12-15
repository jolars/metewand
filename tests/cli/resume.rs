#![cfg(unix)]

use super::support;

use std::{fs, path::Path, process::Command};

use crate::core::public_schemas::{PublicSchema, public_schema_catalog};
use crate::runtime::publication::verify_finalized_directory;
use serde_json::Value;
use tempfile::TempDir;

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn repository() -> TempDir {
    let root = TempDir::new().unwrap();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fixed-dataset"),
        root.path(),
    );
    let path = root.path().join("metewand.yaml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest.replace("measurement-repetitions: 1", "measurement-repetitions: 3"),
    )
    .unwrap();
    root
}

fn run(root: &Path, flags: &[&str]) -> (i32, Value) {
    run_to(root, "run", flags)
}

fn run_to(root: &Path, destination: &str, flags: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root)
        .args(["run", "--output-dir", destination, "--output", "json"])
        .args(flags)
        .output()
        .unwrap();
    let document: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
    public_schema_catalog()
        .unwrap()
        .validate(PublicSchema::RunOutput.repository_path(), &document)
        .unwrap();
    (output.status.code().unwrap(), document)
}

#[test]
fn candidate_run_observation_and_slot_filters_preserve_identities_and_form_a_union() {
    let root = repository();
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args(["plan", "--output", "json"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    let candidate = &plan["data"]["experiments"][0]["candidates"][0];
    let specification = &candidate["specifications"][0];
    let (code, baseline) = run(root.path(), &["--max-attempts", "1"]);
    assert_eq!(code, 0, "{baseline}");
    let baseline = &baseline["data"]["attempts"][0];
    let attempt: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join("run")
                .join(baseline["attempt_directory"].as_str().unwrap())
                .join("attempt.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let observation: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join("run")
                .join(baseline["observation_directory"].as_str().unwrap())
                .join("observation.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let selectors = [
        (candidate["id"].as_str().unwrap().to_owned(), 2),
        (specification["id"].as_str().unwrap().to_owned(), 2),
        (
            specification["observation_slots"][0]
                .as_str()
                .unwrap()
                .to_owned(),
            1,
        ),
        (
            attempt["provenance"]["data"]["context"]["resolved_attempt_slot"]["specification"]
                .as_str()
                .unwrap()
                .to_owned(),
            2,
        ),
        (observation["slot_id"].as_str().unwrap().to_owned(), 1),
        (baseline["resolved_slot_id"].as_str().unwrap().to_owned(), 1),
        (
            format!(
                "run-store-v1:unconditional:{}",
                candidate["id"].as_str().unwrap()
            ),
            2,
        ),
    ];
    for (index, (selector, expected)) in selectors.iter().enumerate() {
        let (code, selected) = run_to(
            root.path(),
            &format!("selection-{index}"),
            &["--select", selector, "--max-attempts", "2"],
        );
        assert_eq!(code, 0, "{selected}");
        assert_eq!(
            selected["data"]["attempts"].as_array().unwrap().len(),
            *expected
        );
        assert_eq!(
            selected["data"]["attempts"][0]["resolved_slot_id"],
            baseline["resolved_slot_id"]
        );
    }
    let slots = &specification["attempt_slots"];
    let (code, union) = run_to(
        root.path(),
        "union",
        &[
            "--select",
            slots[0].as_str().unwrap(),
            "--select",
            slots[1].as_str().unwrap(),
            "--select",
            slots[0].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{union}");
    assert_eq!(union["data"]["attempts"].as_array().unwrap().len(), 2);
    let (code, previous_observation) = run(
        root.path(),
        &[
            "--resume",
            "--select",
            baseline["observation_id"].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{previous_observation}");
    assert_eq!(
        previous_observation["data"]["attempts"],
        serde_json::json!([])
    );
}

#[test]
fn repeated_run_resumes_without_repeating_accepted_slots() {
    let root = repository();
    let (code, first) = run(root.path(), &["--max-attempts", "1"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["data"]["attempts"].as_array().unwrap().len(), 1);
    let attempt = &first["data"]["attempts"][0];
    let directory = root
        .path()
        .join("run")
        .join(attempt["attempt_directory"].as_str().unwrap());
    let bytes = fs::read(directory.join("attempt.json")).unwrap();
    let (code, second) = run(root.path(), &[]);
    assert_eq!(code, 0, "{second}");
    assert_eq!(second["data"]["attempts"].as_array().unwrap().len(), 2);
    for next in second["data"]["attempts"].as_array().unwrap() {
        assert_ne!(next["resolved_slot_id"], attempt["resolved_slot_id"]);
    }
    assert_eq!(fs::read(directory.join("attempt.json")).unwrap(), bytes);
    verify_finalized_directory(&directory).unwrap();
    let (code, third) = run(root.path(), &[]);
    assert_eq!(code, 0, "{third}");
    assert_eq!(third["data"]["attempts"], serde_json::json!([]));
}

#[test]
fn local_resume_reports_unverified_dependencies_only_when_reusing_measurements() {
    let root = repository();
    let run = |flags: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
            .current_dir(root.path())
            .args(["run", "--output-dir", "run", "--output", "json"])
            .args(flags)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let attempts = report["data"]["attempts"].as_array().unwrap().len();
        (attempts, String::from_utf8(output.stderr).unwrap())
    };
    let notice = "Reused saved measurements with unverified local worker dependencies.\n";
    assert_eq!(run(&["--max-attempts", "1"]), (1, String::new()));
    assert_eq!(run(&[]), (2, notice.into()));
    assert_eq!(run(&[]), (0, notice.into()));

    // An edited worker has new measurement identities in the same run directory.
    let worker = root.path().join("worker.py");
    let mut source = fs::read_to_string(&worker).unwrap();
    source.push_str("\n# Changed source.\n");
    fs::write(worker, source).unwrap();
    assert_eq!(run(&[]), (3, String::new()));
}

#[test]
fn invocation_bounds_shrink_concurrency_batches_without_changing_the_policy() {
    let root = repository();
    let path = root.path().join("metewand.yaml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        support::replace_yaml(
            &manifest,
            "timing-scope:",
            "max-concurrency: 3\ntiming-scope:",
        ),
    )
    .unwrap();
    for (flags, expected) in [
        (vec!["--max-attempts", "2"], 2),
        (vec!["--resume", "--max-attempts", "2"], 1),
    ] {
        let (code, report) = run(root.path(), &flags);
        assert_eq!(code, 0, "{report}");
        let attempts = report["data"]["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), expected);
        for (lane, attempt) in attempts.iter().enumerate() {
            let document: Value = serde_json::from_slice(
                &fs::read(
                    root.path()
                        .join("run")
                        .join(attempt["attempt_directory"].as_str().unwrap())
                        .join("attempt.json"),
                )
                .unwrap(),
            )
            .unwrap();
            let context = &document["provenance"]["data"]["context"];
            assert_eq!(context["execution_policy"]["max_concurrency"], 3);
            assert_eq!(context["concurrency"]["batch_size"], expected);
            assert_eq!(context["concurrency"]["lane_index"], lane);
        }
    }
}

#[test]
fn a_live_worker_renews_its_lease_and_records_its_current_phase() {
    let root = gated_repository();
    let process = spawn_run(root.path(), &[]);
    wait_for_workers(root.path(), 1);
    std::thread::sleep(std::time::Duration::from_secs(6));
    let output = Command::new("python3").args(["-c", "import json, sqlite3, sys; db = sqlite3.connect(sys.argv[1]); print(json.dumps(db.execute(\"SELECT l.expires_at_ns - l.acquired_at_ns, a.state FROM leases l JOIN attempts a ON a.id = l.attempt_id WHERE l.purpose = 'reservation'\").fetchone()))"]).arg(root.path().join("run/run.sqlite3")).output().unwrap();
    fs::write(root.path().join("release"), "release").unwrap();
    let completed = process.wait_with_output().unwrap();
    assert!(completed.status.success(), "{completed:?}");
    assert!(output.status.success(), "{output:?}");
    let lease: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(lease[0].as_u64().unwrap() > 34_000_000_000);
    assert_eq!(lease[1], "executing");
}

#[test]
fn status_and_explain_observe_a_live_execution_without_recovering_it() {
    let root = gated_repository();
    let process = spawn_run(root.path(), &[]);
    wait_for_workers(root.path(), 1);
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args(["status", "--output-dir", "run", "--output", "json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let explanation = report["data"]["attempts"][0]["id"].as_str().map(|id| {
        Command::new(env!("CARGO_BIN_EXE_metewand"))
            .current_dir(root.path())
            .args(["explain", id, "--output-dir", "run", "--output", "json"])
            .output()
            .unwrap()
    });
    fs::write(root.path().join("release"), "release").unwrap();
    let completed = process.wait_with_output().unwrap();
    assert!(completed.status.success(), "{completed:?}");
    assert!(output.status.success(), "{output:?}");
    public_schema_catalog()
        .unwrap()
        .validate(PublicSchema::InspectionOutput.repository_path(), &report)
        .unwrap();
    assert_eq!(report["data"]["summary"]["active_slots"], 1);
    assert_eq!(report["data"]["summary"]["pending_slots"], 2);
    assert_eq!(report["data"]["attempts"][0]["state"], "executing");
    assert_eq!(report["data"]["attempts"][0]["recovery_required"], false);
    let explanation = explanation.unwrap();
    assert!(explanation.status.success(), "{explanation:?}");
    let explanation: Value = serde_json::from_slice(&explanation.stdout).unwrap();
    assert_eq!(
        explanation["data"]["subject"]["record"]["state"],
        "executing"
    );
    assert!(
        !explanation["data"]["subject"]["record"]["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn selected_logical_slot_executes_only_that_slot() {
    let root = repository();
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args(["plan", "--output", "json"])
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    let slot =
        plan["data"]["experiments"][0]["candidates"][0]["specifications"][0]["attempt_slots"][1]
            .as_str()
            .unwrap();
    let (code, report) = run(root.path(), &["--select", slot]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["data"]["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(report["data"]["attempts"][0]["logical_slot_id"], slot);
}

#[test]
fn retries_require_authorization_and_preserve_failed_attempt_bytes() {
    let root = repository();
    let worker = root.path().join("worker.py");
    let source = fs::read_to_string(&worker).unwrap();
    let marker = root.path().join("fail");
    fs::write(&marker, "fail").unwrap();
    fs::write(&worker, source.replace("elif method == \"execute\":", &format!("elif method == \"execute\":\n            if Path({:?}).exists():\n                os._exit(9)", marker.to_str().unwrap()))).unwrap();
    let (code, first) = run(root.path(), &["--max-attempts", "1"]);
    assert_eq!(code, 5, "{first}");
    let attempt = &first["data"]["attempts"][0];
    let directory = root
        .path()
        .join("run")
        .join(attempt["attempt_directory"].as_str().unwrap());
    let original = fs::read(directory.join("attempt.json")).unwrap();
    let (_, resumed) = run(root.path(), &[]);
    assert_eq!(resumed["data"]["summary"]["failed_attempts"], 2);
    assert!(
        resumed["data"]["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|next| next["resolved_slot_id"] != attempt["resolved_slot_id"])
    );
    fs::remove_file(marker).unwrap();
    let (code, retry) = run(
        root.path(),
        &[
            "--retry",
            "--select",
            attempt["attempt_id"].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{retry}");
    assert_eq!(retry["data"]["attempts"].as_array().unwrap().len(), 1);
    let next = &retry["data"]["attempts"][0];
    assert_ne!(next["attempt_id"], attempt["attempt_id"]);
    assert_eq!(next["resolved_slot_id"], attempt["resolved_slot_id"]);
    let document: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join("run")
                .join(next["attempt_directory"].as_str().unwrap())
                .join("attempt.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(document["retry_index"], 1);
    assert_eq!(fs::read(directory.join("attempt.json")).unwrap(), original);
    verify_finalized_directory(&directory).unwrap();
    let (code, no_op) = run(
        root.path(),
        &[
            "--resume",
            "--retry",
            "--select",
            attempt["attempt_id"].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{no_op}");
    assert_eq!(no_op["data"]["attempts"], serde_json::json!([]));
}

#[test]
fn unknown_selection_and_invalid_bounds_do_not_create_a_run() {
    for flags in [
        vec!["--select", "unknown"],
        vec!["--max-attempts", "0"],
        vec!["--max-attempts", "9007199254740992"],
    ] {
        let root = repository();
        let (code, report) = run(root.path(), &flags);
        assert_eq!(code, 2, "{report}");
        assert!(!root.path().join("run").exists());
    }
}

fn gated_repository() -> TempDir {
    let root = repository();
    let worker = root.path().join("worker.py");
    let source = fs::read_to_string(&worker).unwrap();
    fs::write(
        &worker,
        source.replace(
            "elif method == \"execute\":",
            &format!(
                r#"elif method == "execute":
            import time
            gate = Path({:?})
            gate.joinpath("started-" + str(os.getpid())).write_text("started")
            while not gate.joinpath("release").exists():
                time.sleep(0.01)"#,
                root.path().to_str().unwrap()
            ),
        ),
    )
    .unwrap();
    root
}

fn spawn_run(root: &Path, flags: &[&str]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root)
        .args([
            "run",
            "--output-dir",
            "run",
            "--output",
            "json",
            "--max-attempts",
            "1",
        ])
        .args(flags)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for_workers(root: &Path, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fs::read_dir(root)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("started-")
        })
        .count()
        < count
    {
        assert!(
            std::time::Instant::now() < deadline,
            "workers did not reach the gate"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn concurrent_retry_candidates_publish_one_acceptance_and_one_superseded_outcome() {
    let root = gated_repository();
    let first = spawn_run(root.path(), &[]);
    wait_for_workers(root.path(), 1);
    let second = spawn_run(root.path(), &["--resume", "--retry"]);
    wait_for_workers(root.path(), 2);
    fs::write(root.path().join("release"), "release").unwrap();
    let mut statuses = Vec::new();
    let mut ids = Vec::new();
    for process in [first, second] {
        let output = process.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        public_schema_catalog()
            .unwrap()
            .validate(PublicSchema::RunOutput.repository_path(), &report)
            .unwrap();
        let attempt = &report["data"]["attempts"][0];
        let status = attempt["status"].as_str().unwrap().to_owned();
        let directory = root
            .path()
            .join("run")
            .join(attempt["attempt_directory"].as_str().unwrap());
        verify_finalized_directory(&directory).unwrap();
        let document: Value =
            serde_json::from_slice(&fs::read(directory.join("attempt.json")).unwrap()).unwrap();
        assert_eq!(document["outcome"]["kind"], status);
        let outcome: Value =
            serde_json::from_slice(&fs::read(directory.join("outcome.json")).unwrap()).unwrap();
        assert_eq!(outcome["state"], status);
        assert_eq!(
            outcome["coordination"]["observations"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|observation| !observation["selected_at_ns"].is_null())
                .count(),
            if status == "accepted" { 1 } else { 0 }
        );
        statuses.push(status);
        ids.push(attempt["attempt_id"].clone());
    }
    statuses.sort();
    assert_eq!(statuses, ["accepted", "superseded"]);
    assert_ne!(ids[0], ids[1]);
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args(["status", "--output-dir", "run", "--output", "json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["data"]["summary"]["accepted_attempts"], 1);
    assert_eq!(status["data"]["summary"]["superseded_attempts"], 1);
    assert_eq!(status["data"]["summary"]["selected_observations"], 1);
    assert_eq!(status["data"]["observations"].as_array().unwrap().len(), 2);
}

#[test]
fn interrupted_attempt_is_recovered_and_restarted_by_default() {
    for recover_before_run in [false, true] {
        let root = gated_repository();
        let mut first = spawn_run(root.path(), &[]);
        wait_for_workers(root.path(), 1);
        first.kill().unwrap();
        first.wait().unwrap();
        fs::write(root.path().join("release"), "release").unwrap();
        let db = rusqlite::Connection::open(root.path().join("run/run.sqlite3")).unwrap();
        let interrupted: String = db
            .query_row("SELECT id FROM attempts", [], |r| r.get(0))
            .unwrap();
        // Release the dead owner's lease so recovery does not need a wall-clock wait.
        db.execute("UPDATE leases SET released_at_ns = acquired_at_ns WHERE purpose = 'reservation' AND released_at_ns IS NULL", []).unwrap();
        if recover_before_run {
            let mut store =
                crate::runtime::run_store::RunStore::open(&root.path().join("run")).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64;
            assert_eq!(store.recover(|| now).unwrap().terminals.len(), 1);
            let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
                .current_dir(root.path())
                .args(["status", "--output-dir", "run", "--output", "json"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let status: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(status["data"]["summary"]["pending_slots"], 3);
            assert_eq!(status["data"]["summary"]["retry_required_slots"], 0);
        }
        let (code, retried) = run(root.path(), &["--select", &interrupted]);
        assert_eq!(code, 0, "{retried}");
        assert_eq!(retried["data"]["summary"]["accepted_attempts"], 1);
        assert_ne!(retried["data"]["attempts"][0]["attempt_id"], interrupted);
        assert_eq!(
            db.query_row(
                "SELECT failure_code FROM attempts WHERE retry_index = 0",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "interrupted_attempt"
        );
        let original: String = db.query_row("SELECT relative_path FROM artifacts WHERE id = (SELECT final_artifact_id FROM attempts WHERE retry_index = 0)", [], |r| r.get(0)).unwrap();
        let directory = root.path().join("run").join(original);
        let bytes = fs::read(directory.join("outcome.json")).unwrap();
        let (code, completed) = run(root.path(), &["--select", &interrupted]);
        assert_eq!(code, 0, "{completed}");
        assert_eq!(completed["data"]["attempts"], serde_json::json!([]));
        assert_eq!(fs::read(directory.join("outcome.json")).unwrap(), bytes);
        verify_finalized_directory(&directory).unwrap();
    }
}

#[test]
fn repeated_run_leaves_a_live_attempt_with_its_owner() {
    let root = gated_repository();
    let first = spawn_run(root.path(), &[]);
    wait_for_workers(root.path(), 1);
    let db = rusqlite::Connection::open(root.path().join("run/run.sqlite3")).unwrap();
    let active: String = db
        .query_row("SELECT id FROM attempts", [], |r| r.get(0))
        .unwrap();
    let (code, repeated) = run(root.path(), &["--select", &active]);
    fs::write(root.path().join("release"), "release").unwrap();
    let completed = first.wait_with_output().unwrap();
    assert!(completed.status.success(), "{completed:?}");
    assert_eq!(code, 0, "{repeated}");
    assert_eq!(repeated["data"]["attempts"], serde_json::json!([]));
    assert_eq!(
        db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn adaptive_measurements_resume_and_stop_independently_per_seed() {
    let root = repository();
    let path = root.path().join("metewand.yaml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest
            .replace(
                "implementation-repetitions: 1",
                "implementation-repetitions: 2",
            )
            .replace(
                "measurement-repetitions: 3",
                "measurement-repetitions: {min: 2, max: 5, min-time-seconds: 0.000000001}",
            )
            .replace("timing-scope:", "max-concurrency: 4\n    timing-scope:"),
    )
    .unwrap();
    let (code, first) = run(root.path(), &["--max-attempts", "1"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["data"]["summary"]["accepted_attempts"], 1);
    assert!(first["data"]["adaptive_measurements"][0]["stop_reason"].is_null());

    let (code, resumed) = run(root.path(), &[]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(resumed["data"]["summary"]["accepted_attempts"], 3);
    let series = &resumed["data"]["adaptive_measurements"];
    let progress = series.as_array().unwrap();
    assert_eq!(progress.len(), 2);
    for progress in progress {
        assert_eq!(progress["accepted_measurements"], 2);
        assert_eq!(progress["stop_reason"], "minimum_time");
    }

    let (code, complete) = run(root.path(), &[]);
    assert_eq!(code, 0, "{complete}");
    assert_eq!(complete["data"]["summary"]["attempt_slots"], 0);
    assert_eq!(complete["data"]["adaptive_measurements"], *series);

    let status = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args(["status", "--output-dir", "run", "--output", "json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["data"]["adaptive_measurements"], *series);
    assert_eq!(status["data"]["summary"]["satisfied_slots"], 4);
    assert_eq!(status["data"]["summary"]["pending_slots"], 0);

    let exported = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .current_dir(root.path())
        .args([
            "export",
            "--output-dir",
            "run",
            "--format",
            "json",
            "--destination",
            "export",
            "--require-complete",
        ])
        .output()
        .unwrap();
    assert!(exported.status.success(), "{exported:?}");
    let results: Value =
        serde_json::from_slice(&fs::read(root.path().join("export/results.json")).unwrap())
            .unwrap();
    assert_eq!(results["adaptive_measurements"], *series);
    assert_eq!(results["completeness"]["complete"], true);
}

#[test]
fn adaptive_measurements_reach_the_cap_when_time_is_below_target() {
    let root = repository();
    let path = root.path().join("metewand.yaml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest.replace(
            "measurement-repetitions: 3",
            "measurement-repetitions: {min: 1, max: 3, min-time-seconds: 3600}",
        ),
    )
    .unwrap();
    let (code, document) = run(root.path(), &["--shared"]);
    assert_eq!(code, 0, "{document}");
    assert_eq!(document["data"]["summary"]["accepted_attempts"], 3);
    let series = &document["data"]["adaptive_measurements"][0];
    assert_eq!(series["accepted_measurements"], 3);
    assert_eq!(series["stop_reason"], "maximum_repetitions");
}

#[test]
fn adaptive_measurements_wait_for_a_failed_slot_to_be_retried() {
    let root = repository();
    let manifest_path = root.path().join("metewand.yaml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    fs::write(
        manifest_path,
        manifest.replace(
            "measurement-repetitions: 3",
            "measurement-repetitions: {min: 1, max: 3, min-time-seconds: 0.000000001}",
        ),
    )
    .unwrap();
    let worker_path = root.path().join("worker.py");
    let worker = fs::read_to_string(&worker_path).unwrap();
    let marker = serde_json::to_string(&root.path().join("executed")).unwrap();
    fs::write(
        worker_path,
        worker.replace(
            "            assert role == \"implementation\" and prepared is not None",
            &format!(
                "            assert role == \"implementation\" and prepared is not None\n\
                 \x20           marker = Path({marker})\n\
                 \x20           if not marker.exists():\n\
                 \x20               marker.touch()\n\
                 \x20               prepared += 1"
            ),
        ),
    )
    .unwrap();

    let (_, first) = run(root.path(), &[]);
    assert_eq!(first["data"]["summary"]["failed_attempts"], 1);
    assert_eq!(first["data"]["summary"]["attempt_slots"], 1);
    let series = &first["data"]["adaptive_measurements"][0];
    assert_eq!(series["accepted_measurements"], 0);
    assert_eq!(series["primary_time_ns"], "0");
    assert!(series["stop_reason"].is_null());

    let (_, paused) = run(root.path(), &[]);
    assert_eq!(paused["data"]["summary"]["attempt_slots"], 0);

    let (code, retried) = run(root.path(), &["--retry"]);
    assert_eq!(code, 0, "{retried}");
    assert_eq!(retried["data"]["summary"]["accepted_attempts"], 1);
    assert_eq!(retried["data"]["summary"]["attempt_slots"], 1);
    assert_eq!(
        retried["data"]["adaptive_measurements"][0]["stop_reason"],
        "minimum_time"
    );
}

#[test]
fn paired_round_membership_survives_coordinator_death_before_worker_completion() {
    let root = gated_repository();
    let manifest = root.path().join("metewand.yaml");
    let source = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        source
            .replace("  reference:", "  reference: &reference")
            .replace("environments:", "  peer: *reference\nenvironments:")
            .replace("implementations: [\"reference\"]", "implementations: [\"reference\", \"peer\"]")
            .replace("measurement-repetitions: 3", "measurement-repetitions: {min: 1, max: 2, min-time-seconds: 0.000000001, paired: true}"),
    ).unwrap();
    let mut coordinator = spawn_run(root.path(), &[]);
    wait_for_workers(root.path(), 1);
    coordinator.kill().unwrap();
    coordinator.wait().unwrap();
    fs::write(root.path().join("release"), "release").unwrap();
    let db = rusqlite::Connection::open(root.path().join("run/run.sqlite3")).unwrap();
    db.execute("UPDATE leases SET released_at_ns = acquired_at_ns WHERE purpose = 'reservation' AND released_at_ns IS NULL", []).unwrap();
    drop(db);

    let export = |destination: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
            .current_dir(root.path())
            .args([
                "export",
                "--output-dir",
                "run",
                "--format",
                "json",
                "--destination",
                destination,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(
            &fs::read(root.path().join(destination).join("results.json")).unwrap(),
        )
        .unwrap()
    };
    let crashed = export("crashed");
    let block = &crashed["comparison_blocks"][0];
    assert_eq!(crashed["comparison_blocks"].as_array().unwrap().len(), 1);
    assert_eq!(block["members"].as_array().unwrap().len(), 2);
    assert_eq!(
        crashed["paired_measurement_groups"][0]["complete_rounds"],
        0
    );

    let mut store = crate::runtime::run_store::RunStore::open(&root.path().join("run")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    assert_eq!(store.recover(|| now).unwrap().terminals.len(), 1);
    drop(store);
    let recovered = export("recovered");
    assert!(
        recovered["comparison_blocks"][0]["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|member| member["status"] == "pending")
    );

    let (code, resumed) = run(root.path(), &[]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(resumed["data"]["summary"]["accepted_attempts"], 2);
    let completed = export("completed");
    assert_eq!(completed["comparison_blocks"][0]["id"], block["id"]);
    assert_eq!(
        completed["paired_measurement_groups"][0]["complete_rounds"],
        1
    );
    assert_eq!(
        completed["paired_measurement_groups"][0]["stop_reason"],
        "minimum_time"
    );
    assert!(
        completed["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|attempt| attempt["failure_code"] == "interrupted_attempt")
    );
}
