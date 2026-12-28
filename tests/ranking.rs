use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use tempfile::tempdir;

fn og(root: &std::path::Path) -> Command {
    thread_local! { static CACHE: tempfile::TempDir = tempdir().unwrap(); }
    let mut cmd = Command::cargo_bin("og").unwrap();
    cmd.current_dir(root)
        .env("OG_CACHE_DIR", CACHE.with(|cache| cache.path().to_owned()));
    cmd
}

fn run(root: &std::path::Path, args: &[&str], code: i32) -> Value {
    let result = og(root)
        .args(args)
        .arg("--json")
        .env("OG_AUTO_BUILD", "1")
        .assert()
        .code(code);
    serde_json::from_slice(&result.get_output().stdout).unwrap()
}

#[test]
fn repeated_regexes_require_evidence_in_the_same_block_before_limiting() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("src.rs"),
        "fn notify() { email(); }\nfn deliver() { notify(); }\nfn deliver_mail() {\n    email();\n    notify();\n}\n",
    )
    .unwrap();
    let hits = run(
        root,
        &[
            "--no-semantic",
            "-n1",
            "-e",
            "^deliver",
            "--regex",
            "email",
            "notify",
        ],
        0,
    );
    assert_eq!(hits[0]["name"], "deliver_mail");
    run(
        root,
        &["--no-semantic", "-e", "^deliver$", "-e", "email", "notify"],
        1,
    );
    og(root)
        .args(["-e", "email", "-e", "[", "notify"])
        .assert()
        .code(2);
}

#[test]
fn typed_arrow_is_a_complete_definition_and_similarity_seed() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let declaration = "export const normalizeLine =\n  (text: string): string => text.trim();";
    fs::write(root.join("lines.ts"), format!(
        "const sample = normalizeLine(input);\n{declaration}\nfunction clean(text: string) {{ return text.trim(); }}\n"
    )).unwrap();

    let hits = run(root, &["--no-semantic", "-n1", "normalizeLine"], 0);
    assert_eq!(hits[0]["name"], "normalizeLine");
    assert_eq!(hits[0]["content"], declaration);
    assert_eq!(hits[0]["line"], 2);
    assert_eq!(hits[0]["end_line"], 3);

    let similar = run(
        root,
        &[
            "similar",
            "--no-semantic",
            "-e",
            "trim",
            "lines.ts#normalizeLine",
        ],
        0,
    );
    assert_eq!(similar[0]["name"], "clean");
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
fn jsdoc_pairs_with_named_exports_without_imports_or_unbound_callbacks() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for ext in ["js", "ts", "tsx"] {
        let path = root.join(format!("codec.{ext}"));
        let prefix = "import { encode } from './codec';\r\n\r\n/** Quasar buffering. */\r\n";
        fs::write(
            &path,
            format!("{prefix}export function anonymous() {{ encode(); }}"),
        )
        .unwrap();
        let hits = run(root, &["quasar", "--no-semantic"], 0);
        assert_eq!(hits[0]["content"], "/** Quasar buffering. */");
        assert_eq!(hits[0]["line"], 3);
        assert_eq!(hits[1]["name"], "anonymous");
        assert_eq!(hits[1]["line"], 4);
        fs::write(&path, format!("{prefix}() => encode();")).unwrap();
        let hits = run(root, &["quasar", "--no-semantic"], 0);
        assert_eq!(hits.as_array().unwrap().len(), 1);
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn rust_method_docs_pair_across_attributes_but_not_the_impl_header() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("view.rs"),
        "impl View {\n    /// Quasar buffering.\n    #[inline]\n    fn drain() { flush(); }\n}\n",
    )
    .unwrap();
    let hits = run(root, &["quasar", "--no-semantic"], 0);
    assert_eq!(hits[0]["content"], "/// Quasar buffering.");
    assert_eq!(hits[1]["name"], "drain");
    assert_eq!(hits[1]["line"], 3);
    let filtered = run(
        root,
        &["flush", "--no-semantic", "-e", "inline", "-e", "flush"],
        0,
    );
    assert_eq!(filtered[0]["name"], "drain");
}

#[test]
fn keyword_mode_matches_spelling_not_domain_associations() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("jobs.rs"),
        "fn gc_generations() {}\nfn cancel_job() {}\nfn status() -> u16 { 429 }",
    )
    .unwrap();
    for query in ["cleanup", "stop", "too many requests"] {
        run(root, &[query, "--no-semantic"], 1);
    }
    for (query, name) in [
        ("gc generations", "gc_generations"),
        ("cancel job", "cancel_job"),
        ("429", "status"),
    ] {
        let hits = run(root, &[query, "--no-semantic"], 0);
        assert_eq!(hits[0]["name"], name);
    }
}

#[test]
fn preview_prefers_a_distinct_setting_over_repeated_service_names() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("service.yaml"),
        "name: worker\nimage: worker\nreplicas: 2\nlabels:\n  role: scheduler\nresources:\n  memory: 128Mi\n").unwrap();
    og(root)
        .args(["worker memory", "--no-semantic", "-C", "1", "service.yaml"])
        .assert()
        .success()
        .stdout(predicates::str::contains("service.yaml:7"))
        .stdout(predicates::str::contains("memory: 128Mi"));
}

#[test]
fn questions_match_the_action_not_just_the_question_words() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("account.rs"),
        "fn sign_out() {}\nfn login() {}\nfn sign_up() {}\nfn check_signature() { hash(); }\nfn log_request() { trace(); }").unwrap();
    fs::write(root.join("guide.txt"), "How do I check the weather?").unwrap();
    for (query, expected) in [
        ("how do I sign out?", "sign_out"),
        ("log in", "login"),
        ("how can I sign up", "sign_up"),
        ("log_request", "log_request"),
    ] {
        let results = run(root, &[query, "--no-semantic"], 0);
        assert_eq!(results[0]["name"], expected, "{query}");
        assert!(
            !results
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["file"] == "guide.txt")
        );
    }
    run(root, &["how do I repair a bicycle", "--no-semantic"], 1);
    run(root, &["how", "--no-semantic"], 0);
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
    // A tie-break changes order, not the weight of a fixture's evidence.
    assert!(hits[1]["score"].as_f64().unwrap() > 0.9 * hits[0]["score"].as_f64().unwrap());
}

#[test]
fn whole_identifier_words_find_definitions_before_repeated_mentions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("imports.ts"),
        "import { ImageResizeOptions, ImageResizeWorker, ImageResizeTask } from './image-resize';\n").unwrap();
    fs::write(
        root.join("worker.ts"),
        "export function resizeImageInWorker() { return resizeImage(); }\n",
    )
    .unwrap();
    fs::write(
        root.join("codec.ts"),
        "export function resizeImage(bytes: Buffer) { return encode(bytes); }\n",
    )
    .unwrap();
    for query in ["image resize", "Resize Image"] {
        let hits = run(root, &[query, "--no-semantic", "-n", "1"], 0);
        assert_eq!(hits[0]["name"], "resizeImage");
    }
    let hits = run(
        root,
        &["image resize", "--no-semantic", "-e", "Worker", "-n", "1"],
        0,
    );
    assert_ne!(hits[0]["name"], "resizeImage");
}

#[test]
fn adjacent_words_find_compact_names_without_a_dictionary() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("service.rs"), "fn moonbeam() {}").unwrap();
    let hits = run(tmp.path(), &["moon beam", "--no-semantic"], 0);
    assert_eq!(hits[0]["name"], "moonbeam");
}

#[test]
fn display_labels_are_not_source_symbols() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("events.ts"),
        "items.map(item => item.value);\nfunction anonymous() { return 42; }\n",
    )
    .unwrap();
    fs::write(root.join("quasar.txt"), "Unrelated paragraph.").unwrap();
    fs::write(root.join("quasar.rs"), "// Unrelated source gap.\n").unwrap();

    let hits = run(root, &["anonymous", "--no-semantic"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["line"], 2);
    let hits = run(root, &["value", "--no-semantic"], 0);
    assert_eq!(hits[0]["name"], "");
    run(root, &["value", "--no-semantic", "-e", "^anonymous$"], 1);
    run(root, &["value", "--no-semantic", "-e", "^$"], 1);
    run(root, &["quasar", "--no-semantic"], 1);
    run(root, &["unrelated", "--no-semantic", "-e", "quasar"], 1);
    let hits = run(root, &["unrelated", "--no-semantic"], 0);
    assert_eq!(hits.as_array().unwrap().len(), 2);
}

#[test]
fn filename_alone_does_not_make_every_function_a_hit() {
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("ledger.rs"), "fn load() {}\nfn save() {}").unwrap();
    run(tmp.path(), &["ledger", "--no-semantic"], 1);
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
    og(root)
        .args([query, "--no-semantic", "-C", "1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("constrain_retries"));
    let hits = run(root, &["constraining", "--no-semantic"], 0);
    assert_eq!(hits[0]["name"], "run");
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
fn literal_subsystem_name_breaks_a_tie_between_identical_implementations() {
    let tmp = tempdir().unwrap();
    for name in ["alpha.rs", "ledger.rs"] {
        fs::write(tmp.path().join(name), "fn persist() { commit_entry(); }").unwrap();
    }
    let hits = run(tmp.path(), &["ledger entry", "--no-semantic", "-n", "1"], 0);
    assert_eq!(hits[0]["file"], "ledger.rs");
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
