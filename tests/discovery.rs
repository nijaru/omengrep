//! Index-free discovery: `og files` is path-only (no contents read, no
//! definitions searched) and `og show` extracts blocks via the shared
//! `Extractor`. Neither creates an index.

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn og() -> Command {
    Command::cargo_bin("og").unwrap()
}

fn write(dir: &Path, name: &str, source: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, source).unwrap();
}

fn json(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn files_matches_path_not_contents_and_creates_no_index() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "src/auth.py", "nothing relevant\n");
    // `auth` appears only in this file's contents, never in its path.
    write(tmp.path(), "src/other.py", "auth auth auth\n");
    og().current_dir(tmp.path())
        .args(["files", "auth"])
        .assert()
        .success()
        .stdout("src/auth.py\n");
    assert!(!tmp.path().join(".og").exists());
}

#[test]
fn files_does_not_search_definitions() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "zzz.rs", "fn unique_token() {}\n");
    write(tmp.path(), "visible.rs", "fn other() {}\n");
    og().current_dir(tmp.path())
        .args(["files", "--json", "unique_token"])
        .assert()
        .code(1)
        .stdout("[]\n")
        .stderr("");
}

#[test]
fn files_json_shape_and_limit() {
    let tmp = TempDir::new().unwrap();
    for name in ["auth1.rs", "auth2.rs", "auth3.rs"] {
        write(tmp.path(), name, "fn anything() {}\n");
    }
    let out = og()
        .current_dir(tmp.path())
        .args(["files", "--json", "-n", "1", "auth"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let parsed = json(&out);
    let hits = parsed.as_array().unwrap();
    assert_eq!(hits.len(), 1);
    for key in ["root", "file", "score", "matches"] {
        assert!(hits[0].get(key).is_some(), "missing {key}");
    }
    assert_eq!(
        hits[0]["root"],
        tmp.path().canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn files_no_match_exits_1_with_empty_json() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "a.rs", "fn alpha() {}\n");
    og().current_dir(tmp.path())
        .args(["files", "--json", "zzz_nothing"])
        .assert()
        .code(1)
        .stdout("[]\n")
        .stderr("");
}

#[test]
fn files_respects_gitignore_hidden_and_explicit_file() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), ".gitignore", "ignored/\n");
    write(tmp.path(), "ignored/secret.rs", "fn unique_token() {}\n");
    write(tmp.path(), ".hidden.rs", "fn unique_token() {}\n");
    write(tmp.path(), "visible.rs", "fn unique_token() {}\n");
    og().current_dir(tmp.path())
        .args(["files", "rs"])
        .assert()
        .success()
        .stdout("visible.rs\n");
    og().current_dir(tmp.path())
        .arg("files")
        .arg("secret")
        .arg(tmp.path().join("ignored/secret.rs"))
        .assert()
        .success()
        .stdout("ignored/secret.rs\n");
}

#[test]
fn files_missing_path_is_error() {
    og().args(["files", "q", "/nonexistent-og-discovery-path"])
        .assert()
        .code(2);
}

#[test]
fn show_by_name_returns_exact_definition() {
    let tmp = TempDir::new().unwrap();
    write(
        tmp.path(),
        "lib.rs",
        "pub fn alpha() {}\n\npub fn beta() {\n    alpha();\n}\n",
    );
    let reference = format!("{}#beta", tmp.path().join("lib.rs").display());
    let out = og()
        .current_dir(tmp.path())
        .args(["show", "--json", &reference])
        .output()
        .unwrap();
    assert!(out.status.success());
    let parsed = json(&out);
    assert_eq!(parsed["line"], serde_json::json!(3));
    assert_eq!(parsed["end_line"], serde_json::json!(5));
    assert_eq!(parsed["type"], serde_json::json!("function"));
    assert_eq!(parsed["name"], serde_json::json!("beta"));
    assert!(parsed["content"].as_str().unwrap().contains("pub fn beta"));
    og().current_dir(tmp.path())
        .args(["show", &reference])
        .assert()
        .success()
        .stdout(predicate::str::contains("pub fn beta() {"));
}

#[test]
fn show_by_line_returns_enclosing_definition() {
    let tmp = TempDir::new().unwrap();
    write(
        tmp.path(),
        "lib.rs",
        "pub fn alpha() {}\n\npub fn beta() {\n    alpha();\n}\n",
    );
    let reference = format!("{}:4", tmp.path().join("lib.rs").display());
    let out = og()
        .current_dir(tmp.path())
        .args(["show", "--json", &reference])
        .output()
        .unwrap();
    assert!(out.status.success());
    let parsed = json(&out);
    assert_eq!(parsed["name"], serde_json::json!("beta"));
    assert_eq!(parsed["line"], serde_json::json!(3));
    assert_eq!(parsed["end_line"], serde_json::json!(5));
}

#[test]
fn show_missing_name_bad_line_and_bad_ref_are_errors() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "lib.rs", "pub fn alpha() {}\n");
    let base = tmp.path().join("lib.rs").display().to_string();
    og().current_dir(tmp.path())
        .args(["show", &format!("{base}#missing")])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no definition named"));
    og().current_dir(tmp.path())
        .args(["show", &format!("{base}:99")])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("out of range"));
    og().current_dir(tmp.path())
        .args(["show", "badref"])
        .assert()
        .code(2);
}
