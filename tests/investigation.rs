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
fn adjacent_comment_keeps_both_citations_and_respects_filters() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("src.rs"),
        "/// Quasar buffering.\r\nfn drain() {}\r\n",
    )
    .unwrap();
    let hits = run(root, &["quasar", "--no-semantic"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[1]["name"], "drain");
    assert_eq!(hits[1]["line"], 2);
    assert_eq!(hits[1]["content"], "fn drain() {}");
    for flags in [["--regex", "Quasar"], ["-n", "1"]] {
        let filtered = run(root, &["quasar", "--no-semantic", flags[0], flags[1]], 0);
        assert_eq!(filtered.as_array().unwrap().len(), 1);
        assert_eq!(filtered[0]["line"], 1);
    }
    for comment in [
        "/// Quasar.\n",
        "//! Quasar.",
        "const X: &str = \"Quasar\";",
    ] {
        fs::write(root.join("src.rs"), format!("{comment}\nfn drain() {{}}\n")).unwrap();
        assert_eq!(
            run(root, &["quasar", "--no-semantic"], 0)
                .as_array()
                .unwrap()
                .len(),
            1,
            "{comment}"
        );
    }
}

#[test]
fn explore_checks_documented_local_calls_after_setup() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let setup = (0..24).map(|i| format!("init_{i}();")).collect::<String>();
    let source = format!(
        "fn quasar_combine() {{ {setup} merge(); fuse(); }}\n\
         fn merge() {{}}\n\
         const N: usize = 1;\n\
         /// Quasar.\n\
         fn fuse() {{}}\n"
    );
    fs::write(root.join("main.rs"), source).unwrap();
    fs::write(root.join("other.rs"), "fn fuse() {}").unwrap();
    for i in 0..10 {
        fs::write(
            root.join(format!("d{i}.rs")),
            format!("fn quasar_combine_{i}() {{}}"),
        )
        .unwrap();
    }
    let plain = run(root, &["quasar combine", "--no-semantic", "-n", "5"], 0);
    assert!(
        !plain
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "fuse")
    );
    let hits = run(
        root,
        &["explore", "quasar combine", "--no-semantic", "-n", "5"],
        0,
    );
    assert!(
        hits.as_array()
            .unwrap()
            .iter()
            .any(|h| h["file"] == "main.rs" && h["name"] == "fuse"),
        "{hits}"
    );
    assert!(
        !hits
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["file"] == "other.rs")
    );
}

#[test]
fn task_vocabulary_finds_compound_symbols_without_a_model() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("main.rs"),
        "fn gc_generations() {}\nfn cleanup() {}\nfn gc_cache() {}\n",
    )
    .unwrap();
    for args in [
        vec!["cleanup obsolete generation", "--no-semantic", "-n", "1"],
        vec![
            "explore",
            "cleanup obsolete generation",
            "--no-semantic",
            "-n",
            "1",
        ],
    ] {
        let hits = run(root, &args, 0);
        assert_eq!(hits[0]["name"], "gc_generations");
    }
    let hits = run(root, &["cleanup", "--no-semantic", "-n", "1"], 0);
    assert_eq!(hits[0]["name"], "cleanup");
}

#[test]
fn live_code_outranks_fixture_copies_before_limiting() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for dir in ["fixtures", "src"] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(
            root.join(dir).join("storage.rs"),
            "fn persist_checkpoint() { write_checkpoint_record(); }",
        )
        .unwrap();
    }
    for query in ["persist_checkpoint", "persist checkpoint record"] {
        let hits = run(root, &["--no-semantic", "-n", "1", query, "."], 0);
        assert_eq!(hits[0]["file"], "src/storage.rs", "{query}");
        let scoped = run(root, &["--no-semantic", "-n", "1", query, "fixtures"], 0);
        assert_eq!(scoped[0]["file"], "fixtures/storage.rs");
    }
    let hits = run(
        root,
        &["--no-semantic", "persist checkpoint fixture", "."],
        0,
    );
    // Identical text still has a small RRF rank difference. Neither
    // copy should carry a fixture penalty when fixtures were requested.
    assert!(hits[1]["score"].as_f64().unwrap() > 0.9 * hits[0]["score"].as_f64().unwrap());
}

#[test]
fn exploration_prefers_named_callee_over_earlier_setup() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("src.rs"),"fn release_generation() { generation_setup(); publish(); }\nfn generation_setup() {}\nfn publish() { commit(); }").unwrap();
    for i in 0..6 {
        fs::write(
            root.join(format!("d{i}.rs")),
            format!("fn release_generation_{i}() {{}}"),
        )
        .unwrap();
    }
    let hits = run(
        root,
        &[
            "explore",
            "release generation publish",
            "--no-semantic",
            "-n",
            "5",
        ],
        0,
    );
    assert!(
        hits.as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["name"] == "publish"),
        "{hits}"
    );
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
fn exploration_prefers_a_caller_that_also_matched_the_query() {
    let tmp = tempdir().unwrap();
    let source = "fn first() { /* quasar rollover */ }\n\
                  fn second() { /* quasar rollover */ }\n\
                  fn third() { /* quasar rollover */ }\n\
                  fn setup() { first(); }\n\
                  fn commit() { second(); /* quasar */ }\n";
    fs::write(tmp.path().join("lib.rs"), source).unwrap();
    let hits = run(
        tmp.path(),
        &["explore", "quasar rollover", "--no-semantic", "-n", "3"],
        0,
    );
    assert_eq!(hits[2]["name"], "commit");
}

#[test]
fn related_word_forms_reach_the_implementation_without_prefix_matches() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let padding = "    work();\n".repeat(32);
    let source = format!(
        "fn run() {{\n{padding}    constrain_retries();\n{padding}}}\nfn unrelated() {{ constraint_table(); }}\n"
    );
    fs::write(root.join("lib.rs"), source).unwrap();
    let query = "constraining throughput";
    let hits = run(root, &[query, "--no-semantic"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["name"], "run");
    let excerpts = run(root, &["explore", query, "--no-semantic"], 0);
    assert!(
        excerpts[0]["content"]
            .as_str()
            .unwrap()
            .contains("constrain_retries")
    );
    run(root, &["constraining", "--no-semantic"], 1);
}

#[test]
fn adjacent_terms_surface_an_explanation_over_repeated_isolated_words() {
    let tmp = tempdir().unwrap();
    let mut source = String::from("fn recover() { /* preserve the journal cursor */ resume(); }\n");
    for i in 0..20 {
        source.push_str(&format!(
            "fn attempt_{i}() {{ journal(); read(); cursor(); journal(); read(); cursor(); }}\n"
        ));
    }
    fs::write(tmp.path().join("lib.rs"), source).unwrap();
    let hits = run(
        tmp.path(),
        &["restore journal cursor?", "--no-semantic", "-n", "1"],
        0,
    );
    assert_eq!(hits[0]["name"], "recover");
}

#[test]
fn exploration_shows_the_unique_local_caller_at_the_call_site() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let padding = "    work();\r\n".repeat(60);
    let between = "    step();\r\n".repeat(18);
    let source = format!(
        "fn helper() {{ /* quasar rollover */ }}\r\nfn drive() {{\r\n{padding}    log(\"λ\"); helper();\r\n{between}    helper();\r\n{padding}}}\r\n"
    );
    let file = root.join("lib.rs");
    fs::write(&file, &source).unwrap();
    fs::write(root.join("other.rs"), "fn unrelated() { helper(); }").unwrap();
    let args = ["explore", "quasar rollover", "--no-semantic"];
    let hits = run(root, &args, 0);
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[1]["name"], "drive");
    assert_eq!(
        hits[1]["content"]
            .as_str()
            .unwrap()
            .matches("helper();")
            .count(),
        2
    );
    assert!(hits[1]["line"].as_u64().unwrap() <= 63 && hits[1]["end_line"].as_u64().unwrap() >= 82);
    let small = run(
        root,
        &[
            "explore",
            "quasar rollover",
            "--no-semantic",
            "--budget",
            "60",
        ],
        0,
    );
    assert!(
        small[1]["content"]
            .as_str()
            .unwrap()
            .contains("log(\"λ\"); helper();")
    );
    for extra in ["fn another() { helper(); }", "fn helper() {}"] {
        fs::write(&file, format!("{source}{extra}")).unwrap();
        let hits = run(root, &args, 0);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{extra}");
    }
}

#[test]
fn cross_file_caller_requires_a_unique_in_scope_lead() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("src")).unwrap();
    let mut helpers = String::from("fn quasar_flush() { /* quasar rollover */ }\n");
    for i in 0..12 {
        helpers.push_str(&format!("fn option_{i}() {{ /* quasar rollover */ }}\n"));
    }
    fs::write(root.join("src/helpers.rs"), helpers).unwrap();
    let driver = format!("fn drive() {{ {} quasar_flush(); }}", "work(); ".repeat(60));
    fs::write(root.join("src/main.rs"), &driver).unwrap();
    let find = |path| {
        let hits = run(
            root,
            &[
                "explore",
                "quasar rollover",
                path,
                "--no-semantic",
                "-n",
                "4",
            ],
            0,
        );
        hits.as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["name"] == "drive")
    };
    assert!(find("."));
    assert!(!find("src/helpers.rs"));
    for extra in ["fn another() { quasar_flush(); }", "fn quasar_flush() {}"] {
        fs::write(root.join("outside.rs"), extra).unwrap();
        assert!(!find("."));
        assert!(find("src"));
    }
}

#[test]
fn compound_file_stem_favors_the_relevant_documented_method() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("other.rs"),
        "/// Restore journal checkpoint on replay.\nfn resume() {}\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("journal-replay.rs"),
        "/// Restore journal checkpoint.\nfn resume() {}\n",
    )
    .unwrap();
    let hits = run(
        tmp.path(),
        &["journal checkpoint replay", "--no-semantic", "-n", "2"],
        0,
    );
    assert_eq!(hits[0]["file"], "journal-replay.rs");
    assert_eq!(hits[1]["file"], "journal-replay.rs");
    assert_eq!(hits[1]["name"], "resume");
}

#[test]
fn query_variants_locate_distant_evidence_in_one_definition() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let padding = "    work();\r\n".repeat(45);
    let source =
        format!("fn process() {{\r\n    open_quasar();\r\n{padding}    close_nebula();\r\n}}");
    fs::write(root.join("lib.rs"), &source).unwrap();
    let full = run(root, &["--no-semantic", "close_nebula"], 0);
    assert_eq!(full[0]["content"], source);
    assert_eq!(full[0]["line"], 1);
    assert_eq!(full[0]["end_line"], 49);

    let hits = run(
        root,
        &[
            "explore",
            "open_quasar",
            "--also",
            "close_nebula",
            "--no-semantic",
            "--budget",
            "120",
        ],
        0,
    );
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 2);
    let mut cost = 0;
    let mut previous = 0;
    for (hit, needle) in hits.iter().zip(["open_quasar", "close_nebula"]) {
        assert_eq!(hit["name"], "process");
        let start = hit["line"].as_u64().unwrap() as usize;
        let end = hit["end_line"].as_u64().unwrap() as usize;
        assert!(start > previous);
        previous = end;
        let content = hit["content"].as_str().unwrap();
        assert!(content.contains(needle));
        assert_eq!(
            content,
            source.lines().collect::<Vec<_>>()[start - 1..end].join("\r\n")
        );
        cost += content.chars().count().div_ceil(4);
    }
    assert!(cost <= 120);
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
fn explore_follows_a_nearby_documented_api_not_an_unrelated_example() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("docs")).unwrap();
    fs::write(
        root.join("docs/guide.md"),
        "# Maintenance\nCall `setup()` first.\nFor hibernation use `engine.persist(state)`.\n",
    )
    .unwrap();
    fs::write(
        root.join("engine.rs"),
        "fn setup() {}\nfn persist() { flush(); }\nfn flush() {}\n",
    )
    .unwrap();
    let args = ["explore", "hibernation", "--no-semantic"];
    let hits = run(root, &args, 0);
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[0]["file"], "docs/guide.md");
    assert_eq!(hits[1]["name"], "persist");
    assert_eq!(hits[1]["line"], 2);
    assert_eq!(hits[1]["content"], "fn persist() { flush(); }");
    let scoped = run(
        root,
        &["explore", "hibernation", "docs", "--no-semantic"],
        0,
    );
    assert_eq!(scoped.as_array().unwrap().len(), 1);
    let plain = run(root, &["hibernation", "--no-semantic"], 0);
    assert_eq!(plain.as_array().unwrap().len(), 1);
}

#[test]
fn documented_names_require_an_unambiguous_definition_and_explicit_reference() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("engine.rs"), "fn persist() {}\n").unwrap();
    let args = ["explore", "hibernation", "--no-semantic"];
    let guide = root.join("guide.md");
    for reference in [
        "`persist`",
        "[see `persist()`](https://example.org/)",
        "[`persist`](../outside.md)",
    ] {
        fs::write(&guide, format!("For hibernation use {reference}.")).unwrap();
        assert_eq!(
            run(root, &args, 0).as_array().unwrap().len(),
            1,
            "{reference}"
        );
    }
    for reference in [":func:`~engine.persist`", "{@link engine.persist}"] {
        fs::write(&guide, format!("For hibernation use {reference}.")).unwrap();
        assert_eq!(run(root, &args, 0)[1]["name"], "persist");
    }
    fs::remove_file(guide).unwrap();
    fs::write(
        root.join("usage.rs"),
        "/// For hibernation use [`Engine::persist`].\nfn begin() {}\n",
    )
    .unwrap();
    let hits = run(root, &args, 0);
    assert_eq!(hits[1]["name"], "begin");
    assert_eq!(hits[2]["name"], "persist");
    fs::write(root.join("other.rs"), "fn persist() {}").unwrap();
    assert_eq!(run(root, &args, 0).as_array().unwrap().len(), 2);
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
