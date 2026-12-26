use std::fs;
use std::path::Path;

use assert_cmd::Command;
use predicates::str::contains;
use serde_json::Value;
use tempfile::tempdir;

fn og(cwd: &Path) -> Command {
    let mut cmd = Command::cargo_bin("og").unwrap();
    cmd.current_dir(cwd)
        .env("OG_AUTO_BUILD", "0")
        .env("TMPDIR", cwd)
        .env("NO_COLOR", "1")
        .arg("--no-semantic");
    cmd
}

#[test]
fn explicit_file_keeps_source_coordinates_and_filters_before_limiting() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("other.rs"), "fn needle_eligible() {}").unwrap();
    fs::write(
        src.join("source.rs"),
        "fn needle_first() {}\n\nfn needle_eligible() {\n}\n",
    )
    .unwrap();
    let output = og(&root)
        .args([
            "--json",
            "-n",
            "1",
            "--type",
            "rust",
            "--regex",
            "eligible",
            "needle",
            "src/source.rs",
        ])
        .assert()
        .success();
    let hits: Vec<Value> = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["root"], src.to_str().unwrap());
    assert_eq!(hits[0]["file"], "source.rs");
    assert_eq!(hits[0]["name"], "needle_eligible");
    assert_eq!(hits[0]["line"], 3);
    assert_eq!(hits[0]["end_line"], 4);
    og(&root)
        .args(["-l", "needle", "src/source.rs"])
        .assert()
        .success()
        .stdout("src/source.rs\n");
    og(&root)
        .args([
            "--json",
            "--exclude",
            "source.rs",
            "needle",
            "src/source.rs",
        ])
        .assert()
        .code(1)
        .stdout("[]\n");
    assert_eq!(fs::read_dir(&src).unwrap().count(), 2);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

#[test]
fn stdin_has_a_literal_dash_path_even_when_a_file_named_dash_exists() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("-"), "disk only").unwrap();
    let output = og(&root)
        .args(["--json", "needle", "-"])
        .write_stdin("needle\nnext\n")
        .assert()
        .success();
    let hits: Vec<Value> = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["root"], root.to_str().unwrap());
    assert_eq!(hits[0]["file"], "-");
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["end_line"], 2);
    og(&root)
        .args(["needle", "-"])
        .write_stdin("needle")
        .assert()
        .success()
        .stdout(contains("-:1\n"));
    og(&root)
        .args(["--json", "--type", "rs", "needle", "-"])
        .write_stdin("needle")
        .assert()
        .code(1)
        .stdout("[]\n");
    og(&root).args(["disk", "./-"]).assert().success();
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

#[test]
fn empty_input_has_no_matches_and_invalid_or_oversize_input_is_an_error() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    og(root)
        .args(["--json", "needle", "-"])
        .write_stdin("")
        .assert()
        .code(1)
        .stdout("[]\n");
    for (input, error) in [
        (vec![0xff], "UTF-8"),
        (b"needle\0".to_vec(), "binary"),
        (vec![b'a'; 1_000_001], "1000000"),
    ] {
        fs::write(root.join("source.txt"), &input).unwrap();
        og(root)
            .args(["needle", "source.txt"])
            .assert()
            .code(2)
            .stderr(contains(error));
        og(root)
            .args(["needle", "-"])
            .write_stdin(input)
            .assert()
            .code(2)
            .stderr(contains(error));
    }
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}
