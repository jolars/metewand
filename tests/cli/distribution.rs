use std::{fs, path::Path, process::Command};

use serde_json::Value;

#[test]
fn package_has_one_binary_and_no_library_target() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["metadata", "--no-deps", "--locked", "--format-version", "1"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let metadata: Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["name"], "metewand");
    let targets = packages[0]["targets"].as_array().unwrap();
    let binaries = targets
        .iter()
        .filter(|target| target["kind"] == serde_json::json!(["bin"]))
        .collect::<Vec<_>>();
    assert_eq!(binaries.len(), 1);
    assert_eq!(binaries[0]["name"], "metewand");
    assert!(targets.iter().all(|target| {
        target["crate_types"]
            .as_array()
            .unwrap()
            .iter()
            .all(|kind| !matches!(kind.as_str(), Some("lib" | "rlib" | "cdylib" | "dylib")))
    }));
}

#[test]
fn build_generates_shell_completions() {
    let completions = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/completions");
    for (filename, excerpt) in [
        ("metewand.bash", "--max-attempts"),
        ("metewand.elv", "restore"),
        ("metewand.fish", "-l cache-dir"),
        ("_metewand.ps1", "Register-ArgumentCompleter"),
        ("_metewand", "#compdef metewand"),
    ] {
        let text = fs::read_to_string(completions.join(filename)).unwrap();
        assert!(text.contains(excerpt), "{filename}: missing {excerpt}");
    }
}

#[test]
fn build_generates_manpages() {
    let man = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/man");
    let main = fs::read_to_string(man.join("metewand.1")).unwrap();
    assert!(main.contains(r"metewand\-archive(1)"));
    let nested = fs::read_to_string(man.join("metewand-cache-root-add.1")).unwrap();
    assert!(nested.contains(r"\fBmetewand cache root add\fR [OPTIONS] \-\-cache\-dir <PATH>"));
    assert!(!man.join("metewand-generate.1").exists());
    assert!(!man.join("metewand-help.1").exists());
}

#[test]
fn documentation_generation_is_not_a_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_metewand"))
        .arg("generate")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("unrecognized subcommand 'generate'"));
}
