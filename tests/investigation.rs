use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn run(root: &std::path::Path, args: &[&str], code: i32) -> Value {
    let result = Command::cargo_bin("og")
        .unwrap()
        .current_dir(root)
        .args(args)
        .arg("--json")
        .env("OG_AUTO_BUILD", "1")
        .assert()
        .code(code);
    serde_json::from_slice(&result.get_output().stdout).unwrap()
}

#[test]
fn exact_definitions_win_across_roots_even_under_a_limit() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for (dir, source) in [
        ("a", "fn refresh_inventory_test() {}"),
        ("b", "fn refresh_inventory() {}"),
    ] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("lib.rs"), source).unwrap();
    }
    for (a, b) in [("a", "b"), ("b", "a")] {
        let hits = run(
            root,
            &[
                "explore",
                "refresh_inventory",
                a,
                b,
                "--no-semantic",
                "-n",
                "1",
            ],
            0,
        );
        assert_eq!(hits[0]["name"], "refresh_inventory");
    }
}

#[test]
fn distinct_same_line_blocks_survive_but_repeated_hits_do_not() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "fn alpha() {} fn beta() {}\n").unwrap();
    let hits = run(
        root,
        &[
            "explore",
            "alpha",
            "--also",
            "beta",
            "--also",
            "alpha",
            "--no-semantic",
        ],
        0,
    );
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[0]["name"], "alpha");
    assert_eq!(hits[1]["name"], "beta");
}

#[test]
fn markdown_fragment_selects_the_target_section() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("index.md"),
        "# Onboarding\n[Details](target.md#data-recovery)\n",
    )
    .unwrap();
    fs::write(
        root.join("target.md"),
        "# Introduction\nIgnore me.\n# Data Recovery\nRestore the backup.\n",
    )
    .unwrap();
    let hits = run(root, &["explore", "onboarding", "--no-semantic"], 0);
    assert_eq!(hits[1]["line"], 3);
    assert_eq!(hits[1]["name"], "Data Recovery");
}

#[test]
fn show_context_between_blocks_and_literal_command_search() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("lib.rs"), "fn files() {}\n\nfn beta() {}\n").unwrap();
    let hit = run(root, &["show", "lib.rs:2"], 0);
    assert_eq!(hit["line"], 1);
    assert_eq!(hit["end_line"], 3);
    assert_eq!(hit["type"], "context");
    Command::cargo_bin("og")
        .unwrap()
        .current_dir(root)
        .args(["--no-semantic", "--", "files", "."])
        .env("OG_AUTO_BUILD", "1")
        .assert()
        .success()
        .stdout(predicates::str::contains("fn files"));
}

#[test]
fn explore_interleaves_roots_and_variants_with_precise_locations() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for (dir, name) in [("first", "refresh_inventory"), ("second", "check_balance")] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(
            root.join(dir).join("lib.rs"),
            format!("\nfn {name}() {{}}\n"),
        )
        .unwrap();
    }
    let hits = run(
        root,
        &[
            "explore",
            "refresh_inventory",
            "first",
            "second",
            "--also",
            "check_balance",
            "--no-semantic",
            "--budget",
            "100",
        ],
        0,
    );
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_ne!(hits[0]["root"], hits[1]["root"]);
    for h in hits.as_array().unwrap() {
        assert_eq!(h["line"], 2);
        assert_eq!(h["end_line"], 2);
        assert_eq!(h["file"], "lib.rs");
    }
    assert_eq!(
        run(
            root,
            &["explore", "nomatchzzzz", "first", "--no-semantic"],
            1
        ),
        serde_json::json!([])
    );
}

#[test]
fn refs_follow_working_tree_and_respect_file_scope() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for file in ["a.rs", "b.rs"] {
        fs::write(root.join(file), "fn run() { build_client().send(); }\n").unwrap();
    }
    run(root, &["outline", "a.rs"], 0);
    assert!(!root.join(".og").exists());
    run(root, &["explore", "run", "--no-semantic"], 0);
    let hits = run(root, &["refs", "build_client", "a.rs"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["kind"], "call");
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["resolution"], "observed");
    fs::write(root.join("a.rs"), "fn run() {}\n").unwrap();
    assert_eq!(
        run(root, &["refs", "build_client", "a.rs"], 1),
        serde_json::json!([])
    );
}

#[test]
fn inline_links_stay_in_scope() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("docs")).unwrap();
    fs::write(
        root.join("docs/index.md"),
        "# Onboarding\n[procedures](../steps.md)\n",
    )
    .unwrap();
    fs::write(root.join("steps.md"), "# Procedures\nRun the installer.\n").unwrap();
    let hits = run(root, &["explore", "onboarding", "--no-semantic"], 0);
    assert_eq!(hits[1]["file"], "steps.md");
    let hits = run(root, &["explore", "onboarding", "docs", "--no-semantic"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 1);
}

#[test]
fn exploration_promotes_a_unique_query_relevant_callee() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("test.rs"),
        "fn test_wait_jitter() { calculate_delay(); }\n",
    )
    .unwrap();
    fs::write(
        root.join("logic.rs"),
        "fn calculate_delay() { let jitter = 3; }\n",
    )
    .unwrap();
    for i in 0..10 {
        fs::write(
            root.join(format!("d{i}.rs")),
            format!("fn wait_jitter_{i}() {{}}\n"),
        )
        .unwrap();
    }
    let hits = run(
        root,
        &["explore", "test_wait_jitter", "--no-semantic", "-n", "3"],
        0,
    );
    assert_eq!(hits[0]["name"], "test_wait_jitter");
    assert!(
        hits.as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "calculate_delay"),
        "{hits}"
    );
}
