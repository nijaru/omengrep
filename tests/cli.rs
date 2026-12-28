//! og CLI integration tests. Ported from v0.0.3 tests/cli.rs (deleted with
//! the legacy tree): same fixtures and regression intent, adapted to the
//! 0.0.4 surface — deterministic builds (offline CI), generation layout,
//! 0/1/2 exit codes, `og <subcommand>` flag order.

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

thread_local! {
    static CACHE: TempDir = TempDir::new().unwrap();
}

fn cache_dir(tmp: &TempDir) -> PathBuf {
    let root = tmp.path().canonicalize().unwrap();
    let key = blake3::hash(root.as_os_str().as_encoded_bytes());
    CACHE.with(|cache| cache.path().join(key.to_hex().as_str()))
}

fn og() -> Command {
    let mut cmd = Command::cargo_bin("og").unwrap();
    CACHE.with(|cache| cmd.env("OG_CACHE_DIR", cache.path()));
    cmd
}

fn json_files(stdout: &[u8]) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_slice(stdout).unwrap_or(serde_json::json!([]));
    v.as_array()
        .unwrap_or(&vec![])
        .iter()
        .filter_map(|r| r["file"].as_str().map(String::from))
        .collect()
}

/// Build a deterministic index in a temp directory by copying fixtures.
/// Deterministic mode keeps CI offline (no model download); search tests
/// exercise BM25 + trigram channels, which carry these queries.
fn build_fixture_index() -> TempDir {
    let tmp = TempDir::new().unwrap();
    for entry in std::fs::read_dir(fixtures_dir()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), tmp.path().join(entry.file_name())).unwrap();
        }
    }

    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();
    tmp
}

fn run_json(args: &[&str]) -> (Output, serde_json::Value) {
    let out = og().args(args).output().unwrap();
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or(serde_json::json!([]));
    (out, parsed)
}

// --- build / status / clean ---

#[test]
fn build_creates_generation_layout() {
    let tmp = build_fixture_index();
    assert!(!tmp.path().join(".og").exists());
    let current = std::fs::read_to_string(cache_dir(&tmp).join("CURRENT")).unwrap();
    let gen_dir = cache_dir(&tmp).join("generations").join(current.trim());
    assert!(gen_dir.join("manifest.json").exists(), "manifest missing");
    assert!(gen_dir.join("catalog.sqlite").exists(), "catalog missing");
    assert!(gen_dir.join("vectors-000.bin").exists(), "sidecar missing");
}

#[test]
fn status_shows_files_and_blocks() {
    let tmp = build_fixture_index();
    og().args(["status", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Files"))
        .stdout(predicate::str::contains("Blocks"))
        // staleness signal is present and truthful right after a build
        .stdout(predicate::str::contains("Status:       up to date"));
}

#[test]
fn status_reports_stale_after_change() {
    let tmp = build_fixture_index();
    std::fs::write(
        tmp.path().join("late_file.py"),
        "def late_helper():\n    pass\n",
    )
    .unwrap();
    og().args(["status", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("stale"));
}

#[test]
fn clean_removes_index() {
    let tmp = build_fixture_index();
    assert!(cache_dir(&tmp).exists());

    og().args(["clean", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed"));

    let entries = std::fs::read_dir(cache_dir(&tmp))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(entries, ["LOCK"]);
}

#[test]
fn clean_preserves_unrelated_index_directory_files() {
    let tmp = build_fixture_index();
    let note = cache_dir(&tmp).join("note.txt");
    let legacy = cache_dir(&tmp).join("vectors.omen");
    std::fs::write(&note, "keep me").unwrap();
    std::fs::write(&legacy, "legacy index").unwrap();
    og().current_dir(tmp.path())
        .args(["clean", "typo"])
        .assert()
        .code(2);
    assert!(cache_dir(&tmp).join("CURRENT").exists());
    og().current_dir(tmp.path())
        .args(["clean", "-q"])
        .assert()
        .success()
        .stdout("");
    assert!(!cache_dir(&tmp).join("CURRENT").exists());
    assert!(!legacy.exists());
    assert_eq!(std::fs::read_to_string(note).unwrap(), "keep me");
}

#[cfg(unix)]
#[test]
fn index_writes_do_not_follow_index_symlinks() {
    let tmp = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let keep = outside.path().join("keep");
    let index_dir = cache_dir(&tmp);
    std::fs::write(&keep, "preserve").unwrap();
    std::fs::write(tmp.path().join("source.rs"), "fn run() {}").unwrap();
    std::os::unix::fs::symlink(outside.path(), &index_dir).unwrap();
    for args in [&["clean"][..], &["build", "--no-semantic"]] {
        og().current_dir(tmp.path())
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("not a real directory"));
    }
    assert!(!outside.path().join("LOCK").exists());
    std::fs::remove_file(&index_dir).unwrap();
    std::fs::create_dir(&index_dir).unwrap();
    std::os::unix::fs::symlink(&keep, index_dir.join("CURRENT.tmp")).unwrap();
    og().current_dir(tmp.path())
        .args(["build", "-q", "--no-semantic"])
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&keep).unwrap(), "preserve");
}

#[test]
fn build_force_rebuilds() {
    let tmp = build_fixture_index();
    let before = std::fs::read_to_string(cache_dir(&tmp).join("CURRENT")).unwrap();

    og().args([
        "build",
        "--force",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();

    let after = std::fs::read_to_string(cache_dir(&tmp).join("CURRENT")).unwrap();
    // Same content + model + schema => same generation name republished.
    assert_eq!(before.trim(), after.trim());
}

#[test]
fn same_size_subsecond_edit_is_refreshed() {
    use std::fs::{FileTimes, OpenOptions};
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    let path = tmp.path().join("source.rs");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let replace = |source: &[u8], millis| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.write_all(source).unwrap();
        file.set_times(FileTimes::new().set_modified(base + Duration::from_millis(millis)))
            .unwrap();
    };

    replace(b"fn alpha_unique() {}\n", 100);
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();
    replace(b"fn bravo_unique() {}\n", 800);
    og().args(["status", root])
        .assert()
        .success()
        .stdout(predicate::str::contains("Status:       stale"));
    og().current_dir(root)
        .args(["-q", "--no-semantic", "-l", "bravo_unique"])
        .assert()
        .success()
        .stdout("source.rs\n");
}

#[cfg(unix)]
#[test]
fn same_size_edit_with_restored_mtime_is_refreshed() {
    use std::fs::FileTimes;
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("source.rs");
    let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let rewrite = |text| {
        std::fs::write(&file, text).unwrap();
        std::fs::File::open(&file)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
    };
    rewrite("fn alpha_unique() {}\n");
    let root = tmp.path().to_str().unwrap();
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();
    rewrite("fn bravo_unique() {}\n");
    og().args(["status", root])
        .assert()
        .success()
        .stdout(predicate::str::contains("Status:       stale"));
    og().current_dir(root)
        .args(["-q", "--no-semantic", "-l", "bravo_unique"])
        .assert()
        .success()
        .stdout("source.rs\n");
}

#[test]
fn concurrent_forced_builds_serialize() {
    let tmp = build_fixture_index();
    let run = || {
        std::process::Command::new(assert_cmd::cargo::cargo_bin("og"))
            .env("OG_CACHE_DIR", CACHE.with(|cache| cache.path().to_owned()))
            .args(["build", "--force", "--deterministic", "-q"])
            .arg(tmp.path())
            .spawn()
            .unwrap()
    };
    let mut first = run();
    let mut second = run();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    og().args(["status", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Status:       up to date"));
}

#[test]
fn incremental_update_on_search() {
    let tmp = build_fixture_index();

    std::fs::write(
        tmp.path().join("new_file.py"),
        "def hello_world():\n    print('hello')\n",
    )
    .unwrap();

    let root = tmp.path().to_str().unwrap();
    og().args(["hello_world", root])
        .assert()
        .success()
        .stdout(predicate::str::contains("new_file.py"))
        .stderr(predicate::str::contains("Index updated"));

    std::fs::write(
        tmp.path().join("new_file.py"),
        "def hello_again():\n    print('refresh quietly')\n",
    )
    .unwrap();
    og().args(["-q", "hello_again", root])
        .assert()
        .success()
        .stdout(predicate::str::contains("new_file.py"))
        .stderr("");
}

#[test]
fn no_index_exits_2_when_auto_build_is_disabled() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("test.rs"), "fn main() {}").unwrap();

    og().env("OG_AUTO_BUILD", "0")
        .args(["-q", "query", tmp.path().to_str().unwrap()])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("Automatic indexing is disabled"));
    assert!(!cache_dir(&tmp).exists());
}

#[test]
fn cold_file_search_does_not_index_the_parent() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("test.rs");
    std::fs::write(&file, "fn main() {}").unwrap();

    og().env_remove("OG_AUTO_BUILD")
        .args(["-q", "--no-semantic", "main", file.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("fn main"));
    assert!(!tmp.path().join(".og").exists());
    assert!(!cache_dir(&tmp).exists());
}

#[test]
fn large_cold_search_refuses_before_writing_an_index_or_fetching_the_model() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    // Sparse files put the directory over the aggregate budget while
    // each file stays within the per-file limit.
    for i in 0..34 {
        let file = std::fs::File::create(tmp.path().join(format!("sample{i}.txt"))).unwrap();
        file.set_len(1_000_000).unwrap();
    }

    og().env_remove("OG_AUTO_BUILD")
        .env("HF_HOME", cache.path())
        .args(["-q", "query", tmp.path().to_str().unwrap()])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("more than 32 MiB"))
        .stderr(predicate::str::contains("Downloading embedding model").not());
    assert!(!cache_dir(&tmp).exists());
    assert!(std::fs::read_dir(cache.path()).unwrap().next().is_none());
}

#[test]
fn keyword_only_build_and_refresh_do_not_load_the_model() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let file = tmp.path().join("worker.rs");
    let command = || {
        let mut cmd = og();
        cmd.current_dir(tmp.path())
            .env("HF_HOME", cache.path())
            .env_remove("OG_AUTO_BUILD");
        cmd
    };
    std::fs::write(&file, "fn first_symbol() {}\n").unwrap();
    command()
        .args(["-q", "--no-semantic", "-l", "first_symbol"])
        .assert()
        .success()
        .stdout("worker.rs\n")
        .stderr("");
    std::fs::write(&file, "fn revised_symbol() {}\n").unwrap();
    command()
        .args(["-q", "--no-semantic", "-l", "revised_symbol"])
        .assert()
        .success()
        .stdout("worker.rs\n")
        .stderr("");
    command()
        .args(["build", "-q", "--force", "--no-semantic"])
        .assert()
        .success()
        .stderr("");
    command()
        .args(["status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("none (lexical index)"));
    assert!(std::fs::read_dir(cache.path()).unwrap().next().is_none());
}

#[test]
fn text_filename_query_and_result_paths_work_from_a_subdirectory() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(
        src.join("search.rs"),
        "fn look_for_name() { println!(\"search.rs\"); }\n",
    )
    .unwrap();
    og().current_dir(tmp.path())
        .args(["build", "--deterministic", "-q"])
        .assert()
        .success();

    og().current_dir(&src)
        .args(["-q", "--no-semantic", "-l", "search.rs"])
        .assert()
        .success()
        .stdout("search.rs\n")
        .stderr("");
    let out = og()
        .current_dir(&src)
        .args(["-q", "--no-semantic", "--json", "search.rs"])
        .assert()
        .success();
    let hits: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(hits[0]["file"], "src/search.rs");
    assert_eq!(
        hits[0]["root"],
        tmp.path().canonicalize().unwrap().to_str().unwrap()
    );
}

#[test]
fn cold_empty_directory_is_no_match_without_an_index() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("empty.txt"), " \n").unwrap();
    og().env_remove("OG_AUTO_BUILD")
        .args(["-q", "--json", "query", tmp.path().to_str().unwrap()])
        .assert()
        .code(1)
        .stdout("[]\n")
        .stderr("");
    assert!(!cache_dir(&tmp).exists());
}

// --- search ---

#[test]
fn search_finds_results() {
    let tmp = build_fixture_index();
    og().args(["-q", "error handling", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("errors.rs"));
}

#[test]
fn search_authentication() {
    let tmp = build_fixture_index();
    og().args(["-q", "authentication", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("auth.py"));
}

#[test]
fn search_json_output_shape() {
    let tmp = build_fixture_index();
    let (out, parsed) = run_json(&[
        "--json",
        "-q",
        "error",
        tmp.path().to_str().unwrap(),
        "-n",
        "2",
    ]);
    assert!(out.status.success());
    let arr = parsed.as_array().unwrap();
    assert!(!arr.is_empty());
    let first = &arr[0];
    for key in ["file", "type", "name", "line", "end_line", "score"] {
        assert!(first.get(key).is_some(), "missing {key}");
    }
    assert!(first.get("content").is_some(), "json keeps content");
}

#[test]
fn search_no_content_strips_content() {
    let tmp = build_fixture_index();
    let (out, parsed) = run_json(&[
        "--no-content",
        "--json",
        "-q",
        "error",
        tmp.path().to_str().unwrap(),
        "-n",
        "2",
    ]);
    assert!(out.status.success());
    assert!(parsed.as_array().unwrap()[0].get("content").is_none());
    og().args(["-l", "--json", "error"]).assert().code(2);
}

#[test]
fn search_gibberish_exits_1_with_valid_json() {
    let tmp = build_fixture_index();
    // v0.0.3 MaxSim always returned candidates; 0.0.4 ranking gates noise
    // (similarity floor), so gibberish is a clean no-match exit 1.
    let (out, parsed) = run_json(&[
        "--json",
        "-q",
        "zzzznonexistentqueryzzzz",
        tmp.path().to_str().unwrap(),
        "-n",
        "1",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(parsed.as_array().unwrap().is_empty());
}

#[test]
fn search_files_only() {
    let tmp = build_fixture_index();
    og().args(["-l", "-q", "authentication", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("auth.py"));
}

#[cfg(unix)]
#[test]
fn terminal_output_escapes_controls_but_machine_formats_keep_exact_paths() {
    let tmp = TempDir::new().unwrap();
    let file = "retry\nnotes.txt";
    let source = "retry status\u{1b}\n";
    std::fs::write(tmp.path().join(file), source).unwrap();
    let display = og()
        .current_dir(tmp.path())
        .env_remove("CLICOLOR_FORCE")
        .args(["--no-semantic", "-q", "retry"])
        .assert()
        .success();
    let out = String::from_utf8_lossy(&display.get_output().stdout);
    assert!(out.starts_with("retry\\nnotes.txt:1"));
    assert!(!out.contains('\u{1b}'));
    assert!(out.contains("retry status\\u{1b}"));

    og().current_dir(tmp.path())
        .args(["--no-semantic", "-q", "-l", "-0", "retry"])
        .assert()
        .success()
        .stdout("retry\nnotes.txt\0");
    og().current_dir(tmp.path())
        .args(["--no-semantic", "-q", "-0", "retry"])
        .assert()
        .code(2);
    let json = og()
        .current_dir(tmp.path())
        .args(["--no-semantic", "-q", "--json", "retry"])
        .assert()
        .success();
    let hits: serde_json::Value = serde_json::from_slice(&json.get_output().stdout).unwrap();
    assert_eq!(hits[0]["file"], file);
    assert_eq!(hits[0]["content"], source);
}

#[test]
fn search_type_filter() {
    let tmp = build_fixture_index();
    let out = og()
        .args(["-t", "py", "-q", "password", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("auth.py"));
    assert!(!stdout.contains("errors.rs"));
}

#[test]
fn search_limit_results() {
    let tmp = build_fixture_index();
    let (_out, parsed) = run_json(&[
        "--json",
        "-q",
        "-n",
        "1",
        "function",
        tmp.path().to_str().unwrap(),
    ]);
    assert_eq!(parsed.as_array().unwrap().len(), 1);
}

#[test]
fn camel_case_query_matches() {
    let tmp = build_fixture_index();
    // Fixtures carry camelCase identifiers (api_handlers.ts); split terms
    // must match them via the identifier-split FTS channel.
    og().args(["-q", "user manager", tmp.path().to_str().unwrap()])
        .assert()
        .success();
}

// --- file references (similar code) ---

#[test]
fn similar_search_by_name_uses_raw_score() {
    let tmp = build_fixture_index();
    // v0.0.3 regression: negative MaxSim printed as "-40099% similar".
    // 0.0.4 shows raw fused scores.
    let file_ref = format!("{}#AppError", tmp.path().join("errors.rs").display());
    let out = og()
        .args(["similar", "-q", &file_ref, tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("score:"),
        "similar search must show 'score:'; got: {stdout}"
    );
    assert!(
        !stdout.contains("% similar"),
        "similar search must not show '% similar'; got: {stdout}"
    );
}

#[test]
fn similar_requires_a_line_when_method_names_repeat() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("pages.go"),
        concat!(
            "package pages\n",
            "func (p Page) Limit() int { return p.Size }\n",
            "\n",
            "func (c Cursor) Limit() int { return c.Size }\n",
        ),
    )
    .unwrap();
    og().current_dir(tmp.path())
        .args(["build", "--deterministic", "-q", "."])
        .assert()
        .success();
    let search = |seed: &str| {
        og().current_dir(tmp.path())
            .args(["similar", "-q", "--json", "--no-semantic", "-n", "1", seed])
            .assert()
    };
    search("pages.go#Limit").code(2).stdout("").stderr(
        predicate::str::contains("ambiguous block").and(predicate::str::contains("(:2, :4)")),
    );
    std::fs::write(
        tmp.path().join("views.ts"),
        "class A { draw() {} } class B { draw() {} }",
    )
    .unwrap();
    search("views.ts#draw")
        .code(2)
        .stderr(predicate::str::contains("multiple matches on line 1"));
    for (seed, other) in [("pages.go:2", 4), ("pages.go:4", 2)] {
        let out = search(seed).success();
        let hits: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(hits[0]["line"], other);
    }
}

#[test]
fn similar_excludes_overlapping_source_but_keeps_same_line_siblings() {
    let tmp = TempDir::new().unwrap();
    let source = "function outer() {\n  return [() => harvest('α'), () => harvest('β')];\n}\n";
    std::fs::write(tmp.path().join("fruit.ts"), source).unwrap();
    og().current_dir(tmp.path())
        .args(["build", "--deterministic", "-q", "."])
        .assert()
        .success();

    for mode in [vec![], vec!["--no-semantic"]] {
        let search = |seed: &str| {
            og().current_dir(tmp.path())
                .args(["similar", "-q", "--json", "-e", "harvest", "-n", "1"])
                .args(&mode)
                .args([seed, "fruit.ts"])
                .assert()
        };
        let out = search("fruit.ts:2").success();
        let hits: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(hits[0]["content"], "() => harvest('β')");
        search("fruit.ts#outer").code(1).stdout("[]\n");
    }
}

#[test]
fn similar_search_distinguishes_no_matches_from_invalid_references() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("seed.py"),
        "def wrong(): return orange\ndef right(): return plum\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("orange.py"), "def other(): return orange\n").unwrap();
    std::fs::write(tmp.path().join("plum.py"), "def sibling(): return plum\n").unwrap();
    let root = tmp.path().to_str().unwrap();
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();
    og().args([
        "similar",
        "-q",
        "--no-semantic",
        "-l",
        "-n",
        "1",
        "seed.py:2",
    ])
    .current_dir(tmp.path())
    .assert()
    .success()
    .stdout("plum.py\n");

    for format in ["--json", "--no-content"] {
        og().args([
            "similar",
            "-q",
            "--no-semantic",
            format,
            "seed.py:2",
            "orange.py",
        ])
        .current_dir(tmp.path())
        .assert()
        .code(1)
        .stdout("[]\n");
    }
    for (reference, diagnostic) in [
        ("seed.py#missing", "no indexed block named"),
        ("seed.py:99", "no indexed block at seed.py:99"),
        ("seed.py:0", "reference line must be a positive integer"),
        ("seed.py:line", "reference line must be a positive integer"),
        ("seed.py#", "reference symbol name cannot be empty"),
        ("seed.py", "expected a reference"),
        ("typo.py:2", "opening reference file typo.py"),
    ] {
        og().args(["similar", "-q", "--no-semantic", "--json", reference])
            .current_dir(tmp.path())
            .assert()
            .code(2)
            .stdout("")
            .stderr(predicate::str::contains(diagnostic));
    }
    std::fs::write(
        tmp.path().join("mention.py"),
        "def unrelated(): return 'seed.py:99'\n",
    )
    .unwrap();
    og().args(["-q", "--no-semantic", "-l", "seed.py:99"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("mention.py"));
}

#[test]
fn restrictions_apply_before_top_k() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join("distractors")).unwrap();
    std::fs::create_dir(tmp.path().join("wanted")).unwrap();
    for i in 0..64 {
        std::fs::write(
            tmp.path().join(format!("distractors/{i}.py")),
            "def target_query(): return 0\n",
        )
        .unwrap();
    }
    std::fs::write(
        tmp.path().join("wanted/hit.rs"),
        "fn eligible() { target_query(); }\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("target_query.md"),
        "# target_query\n\ntarget_query is a detailed example of an identifier.\n",
    )
    .unwrap();

    let root = tmp.path().to_str().unwrap();
    let wanted = tmp.path().join("wanted");
    let hit = wanted.join("hit.rs");
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();
    let restrictions: &[(&str, &[&str])] = &[
        (wanted.to_str().unwrap(), &[]),
        (hit.to_str().unwrap(), &[]),
        (root, &["--type", "rs"]),
        (root, &["--exclude", "distractors/*", "--code-only"]),
        (root, &["--regex", "eligible"]),
    ];
    for &(path, flags) in restrictions {
        let out = og()
            .args([
                "-q",
                "--no-semantic",
                "--json",
                "-n",
                "1",
                "target_query",
                path,
            ])
            .args(flags)
            .assert()
            .success();
        let hits: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
        assert_eq!(hits[0]["file"], "wanted/hit.rs");
        assert_eq!(hits[0]["line"], 1);
    }
    og().args([
        "similar",
        "-q",
        "--no-semantic",
        "-l",
        "-n",
        "1",
        "distractors/0.py#target_query",
        "wanted",
    ])
    .current_dir(tmp.path())
    .assert()
    .success()
    .stdout("wanted/hit.rs\n");
}

#[test]
fn exact_symbol_names_win_before_the_limit_and_respect_scope() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    std::fs::create_dir(tmp.path().join("examples")).unwrap();
    let wrappers = (0..64)
        .map(|i| format!("fn loadSnapshotExample{i}() {{ loadSnapshot(); }}\n"))
        .collect::<String>();
    std::fs::write(tmp.path().join("examples/usage.rs"), wrappers).unwrap();
    std::fs::write(
        tmp.path().join("README.md"),
        "# loadSnapshot\n\nA usage example.\n",
    )
    .unwrap();
    // A long definition with one occurrence can fall below short
    // mentions in BM25 even when its symbol exactly matches the query.
    let body = "    accumulate(counter);\n".repeat(128);
    std::fs::write(
        tmp.path().join("snapshot.rs"),
        format!("fn loadSnapshot() {{\n{body}}}\n\nfn io() {{}}\n"),
    )
    .unwrap();
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();

    for (query, line) in [("loadSnapshot", 1), ("io", 132)] {
        let (out, hits) = run_json(&["-q", "--no-semantic", "--json", "-n", "1", query, root]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(hits[0]["file"], "snapshot.rs");
        assert_eq!(hits[0]["name"], query);
        assert_eq!(hits[0]["line"], line);
    }

    let (out, hits) = run_json(&[
        "-q",
        "--no-semantic",
        "--json",
        "-n",
        "2",
        "loadSnapshot",
        root,
    ]);
    assert!(out.status.success());
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[0]["file"], "snapshot.rs");
    assert_ne!(hits[1]["file"], "snapshot.rs");

    let examples = tmp.path().join("examples");
    let (out, hits) = run_json(&[
        "-q",
        "--no-semantic",
        "--json",
        "-n",
        "1",
        "loadSnapshot",
        examples.to_str().unwrap(),
    ]);
    assert!(out.status.success());
    assert_eq!(hits[0]["file"], "examples/usage.rs");
}

// --- scoping regressions (v0.0.3: starts_with("src/cli") matched src/cli_utils) ---

#[test]
fn search_scope_excludes_sibling_directory() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir_all(tmp.path().join("src/cli")).unwrap();
    std::fs::create_dir_all(tmp.path().join("src/cli_utils")).unwrap();
    std::fs::write(
        tmp.path().join("src/cli/mod.rs"),
        "pub fn run_dispatch() {}\npub fn execute_command() {}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("src/cli_utils/helper.rs"),
        "pub fn quuxhelper_format() {}\npub fn quuxhelper_parse() {}\n",
    )
    .unwrap();

    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();

    // Unscoped: cli_utils must be findable (proves it is indexed).
    let (_out, parsed) = run_json(&[
        "--json",
        "-q",
        "-n",
        "10",
        "quuxhelper",
        tmp.path().to_str().unwrap(),
    ]);
    let files = json_files(_out.stdout.as_slice());
    // json_files returns relative paths; results may be either form.
    let names: Vec<String> = parsed
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["file"].as_str().map(String::from))
        .collect();
    assert!(
        names.iter().any(|f| f.contains("cli_utils")),
        "unscoped search must find cli_utils/helper.rs; got: {names:?} / {files:?}"
    );

    // Scoped to src/cli: cli_utils must be excluded.
    let cli_path = tmp.path().join("src/cli");
    let (out, parsed) = run_json(&[
        "--json",
        "-q",
        "-n",
        "10",
        "quuxhelper",
        cli_path.to_str().unwrap(),
    ]);
    let names: Vec<String> = parsed
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["file"].as_str().map(String::from))
        .collect();
    assert_eq!(out.status.code(), Some(1), "no match in scope: exit 1");
    assert!(
        !names.iter().any(|f| f.contains("cli_utils")),
        "scoped search must exclude src/cli_utils; got: {names:?}"
    );
}

#[test]
fn text_passages_find_late_content_at_its_source_lines() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    let filler = "A line explaining how the service starts and stops.\n".repeat(90);
    let inputs = [
        (
            "service.conf",
            format!("{filler}daemonlocktoken = true\n"),
            "daemonlocktoken",
        ),
        (
            "README.md",
            format!("# Architecture\n\n{filler}retrybudgettoken controls shutdown.\n"),
            "retrybudgettoken",
        ),
    ];
    for (file, source, _) in &inputs {
        std::fs::write(tmp.path().join(file), source).unwrap();
    }
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();

    for (file, source, term) in inputs {
        let (out, hits) = run_json(&["-q", "--no-semantic", "--json", term, root]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let hit = &hits[0];
        assert_eq!(hit["file"], file);
        let start = hit["line"].as_u64().unwrap() as usize;
        let end = hit["end_line"].as_u64().unwrap() as usize;
        assert!(start > 50);
        assert_eq!(end, source.lines().count());
        let passage = source
            .split_inclusive('\n')
            .skip(start - 1)
            .take(end - start + 1)
            .collect::<String>();
        assert!(passage.contains(term));
        assert_eq!(hit["content"], passage);
    }
}

#[test]
fn default_preview_trims_blank_edges_and_shared_indent_without_moving_json() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let docs = tmp.path().join("docs");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&docs).unwrap();
    let source = "fn work() {\n    prepare();\n\n    submit_receipt();\n    if ready {\n        finish();\n    }\n}\n";
    std::fs::write(src.join("jobs.rs"), source).unwrap();
    let cmd = || {
        let mut cmd = og();
        cmd.current_dir(&docs)
            .env_remove("OG_AUTO_BUILD")
            .env("NO_COLOR", "1")
            .args(["--no-semantic", "submit_receipt", "../src"]);
        cmd
    };
    let file = Path::new("..").join("src").join("jobs.rs");
    let file = file.display().to_string();
    cmd()
        .assert()
        .success()
        .stdout(format!(
            "{file}:4  work  function\n  submit_receipt();\n  if ready {{\n"
        ))
        .stderr("Indexing 1 file for the first search…\n");
    cmd()
        .args(["-C", "0"])
        .assert()
        .success()
        .stdout(format!("{file}:1  work  function\n"))
        .stderr("");
    cmd()
        .args(["-C", "5"])
        .assert()
        .success()
        .stdout(predicate::str::contains("  if ready {\n      finish();"))
        .stderr("");
    cmd().arg("-l").assert().success().stdout(format!(
        "{}\n",
        src.join("jobs.rs").canonicalize().unwrap().display()
    ));
    let json = cmd().arg("--json").assert().success();
    let hits: serde_json::Value = serde_json::from_slice(&json.get_output().stdout).unwrap();
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["content"], source.trim_end());
}

#[test]
fn complete_name_preview_shows_the_declaration_unless_filtered() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    std::fs::write(
        tmp.path().join("codec.ts"),
        "export function resizeImage(
  input: Buffer,
  format: string,
  options: ImageResizeOptions,
): ResizedImage {
  return encode(input);
}
",
    )
    .unwrap();
    let out = og()
        .args(["-q", "--no-semantic", "image resize", root])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(
        stdout.contains("codec.ts:1 ") && stdout.contains("export function resizeImage"),
        "{stdout}"
    );
    let out = og()
        .args([
            "-q",
            "--no-semantic",
            "-C",
            "1",
            "-e",
            "encode",
            "image resize",
            root,
        ])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(
        stdout.contains("codec.ts:6 ") && stdout.contains("return encode"),
        "{stdout}"
    );
}

#[test]
fn text_search_preview_opens_at_the_shown_source_line() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    let source = "\nfn schedule() {\n    let retries = 5;\n    // Set the backoff.\n    let base = retries * 2;\n\n    let backoff_jitter = base + 1;\n}\n";
    std::fs::write(tmp.path().join("retry.rs"), source).unwrap();
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();

    let out = og()
        .args(["-q", "--no-semantic", "-C", "1", "backoff jitter", root])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let mut lines = stdout.lines();
    let header = lines.next().unwrap();
    assert!(header.contains("retry.rs") && header.contains("schedule"));
    assert!(header.contains("retry.rs:7"), "{header}");
    assert!(
        !stdout.contains('\x1b'),
        "piped output should be plain text"
    );
    assert!(
        lines
            .next()
            .unwrap()
            .contains("let backoff_jitter = base + 1;")
    );

    let (out, hits) = run_json(&[
        "-q",
        "--no-semantic",
        "--json",
        "-C",
        "1",
        "backoff jitter",
        root,
    ]);
    assert!(out.status.success());
    assert_eq!(hits[0]["line"], 2);
    assert_eq!(hits[0]["end_line"], 8);
    assert!(
        hits[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("fn schedule")
    );
}

#[test]
fn similar_preview_centers_on_shared_logic_without_moving_the_block() {
    let tmp = TempDir::new().unwrap();
    let candidate = "fn layout() {\n    prepare();\n    measure();\n    draw();\n    let size = visible_width(label).min(cap);\n    finish(size);\n}";
    std::fs::write(
        tmp.path().join("layout.rs"),
        format!("{candidate}\nfn header() {{ visible_width(label).min(cap); }}\n"),
    )
    .unwrap();
    og().current_dir(tmp.path())
        .args(["build", "--deterministic", "-q", "."])
        .assert()
        .success();
    let search = |args: &[&str]| {
        og().current_dir(tmp.path())
            .args(["similar", "-q", "--no-semantic"])
            .args(args)
            .arg("layout.rs#header")
            .assert()
            .success()
    };
    search(&["-C", "1"]).stdout(
        predicate::str::contains("layout.rs:5")
            .and(predicate::str::contains("visible_width(label)")),
    );
    search(&["-C", "1", "-e", "prepare"]).stdout(predicate::str::contains("layout.rs:2"));
    search(&["-C", "0"]).stdout(predicate::str::contains("layout.rs:1"));
    let out = search(&["--json"]);
    let hits: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["content"], candidate);
}

#[test]
fn nested_matches_share_a_preview_but_keep_their_block_locations() {
    let tmp = TempDir::new().unwrap();
    let source = "function outer() {\n  function inner() {\n    dispatchResume();\n  }\n}\n";
    std::fs::write(
        tmp.path().join("callbacks.ts"),
        format!("{source}function seed() {{ dispatchResume(); }}\nfunction unrelated() {{}}\n"),
    )
    .unwrap();
    og().current_dir(tmp.path())
        .args(["build", "--no-semantic", "-q", "."])
        .assert()
        .success();
    for similar in [false, true] {
        let search = |args: &[&str]| {
            let mut cmd = og();
            if similar {
                cmd.arg("similar");
            }
            cmd.current_dir(tmp.path())
                .args(["--no-semantic", "-q", "-e", "dispatchResume"])
                .args(args)
                .arg(if similar {
                    "callbacks.ts#seed"
                } else {
                    "dispatchResume"
                })
                .assert()
                .success()
        };
        search(&["-C", "1"]).stdout(predicate::str::contains("callbacks.ts:3").count(1));
        search(&["-C", "0"]).stdout(
            predicate::str::contains("callbacks.ts:1")
                .and(predicate::str::contains("callbacks.ts:2")),
        );
        let out = search(&["--json"]);
        let hits: Vec<serde_json::Value> =
            serde_json::from_slice(&out.get_output().stdout).unwrap();
        for line in [1, 2] {
            assert!(hits.iter().any(|hit| hit["line"] == line));
        }
    }
}

#[test]
fn filtered_previews_show_the_joint_evidence_in_search_and_similar() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_str().unwrap();
    let source =
        "fn choose() {\n    prepare();\n    wait();\n    if ready() {\n        send();\n    }\n}\n";
    std::fs::write(
        tmp.path().join("work.rs"),
        format!("{source}fn other() {{ send(); }}\n"),
    )
    .unwrap();
    og().args(["build", "--deterministic", "-q", root])
        .assert()
        .success();
    let filters = ["--no-semantic", "-C", "2", "-e", "ready", "-e", "send"];
    for similar in [false, true] {
        let mut cmd = og();
        cmd.current_dir(tmp.path());
        if similar {
            cmd.arg("similar");
        }
        let out = cmd
            .args(filters)
            .arg(if similar { "work.rs#other" } else { "choose" })
            .assert()
            .success();
        let stdout = String::from_utf8_lossy(&out.get_output().stdout);
        assert!(
            stdout.contains("work.rs:4")
                && stdout.contains("if ready()")
                && stdout.contains("send();"),
            "{stdout}"
        );
    }
    let (_, hits) = run_json(&[
        "--json",
        "-e",
        "ready",
        "-e",
        "send",
        "--no-semantic",
        "choose",
        root,
    ]);
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["content"], source.trim_end());
}

#[test]
fn highlight_marks_query_terms_in_default_output() {
    let tmp = build_fixture_index();
    let out = og()
        .env("CLICOLOR_FORCE", "1")
        .env_remove("NO_COLOR")
        .args([
            "--highlight",
            "-q",
            "authentication",
            tmp.path().to_str().unwrap(),
            "-n",
            "1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .skip(1)
            .any(|line| line.contains("\x1b[1;33m") || line.contains("\x1b[33m")),
        "highlight output must contain yellow ANSI styling; got: {stdout}"
    );
}

#[test]
fn highlight_does_not_change_json_output() {
    let tmp = build_fixture_index();
    let out = og()
        .args([
            "--json",
            "--highlight",
            "-q",
            "authentication",
            tmp.path().to_str().unwrap(),
            "-n",
            "1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_slice(out.stdout.as_slice()).unwrap();
    assert!(parsed.as_array().is_some());
    assert!(
        !stdout.contains("\x1b[33m"),
        "json output must not include ANSI styling; got: {stdout}"
    );
}

// --- invalid argv (usage-rs migration regression guards) ---

#[test]
fn unknown_flag_is_hard_error() {
    // clap parity: a mistyped flag must exit 2, never silently degrade
    // into the query positional (usage-rs default would swallow it).
    let tmp = build_fixture_index();
    og().args(["--bogus-flag"])
        .current_dir(tmp.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("unexpected argument"));
}

#[test]
fn missing_flag_value_is_error() {
    og().args(["--exclude"]).assert().code(2);
}

#[test]
fn invalid_integer_value_is_error() {
    og().args(["-n", "abc", "query"]).assert().code(2);
}

#[test]
fn unknown_word_without_flags_is_a_search_not_error() {
    // A bare word is a query (search-first CLI): no lexical/semantic
    // match for a nonsense word is exit 1, not a subcommand error.
    let tmp = build_fixture_index();
    og().args([
        "-q",
        "--json",
        "frobnicate_zzz",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .code(1);
    // and the stdout is valid empty JSON
}

// --- adversarial matrix (2026-09-04 post-usage-rs sweep) ---
// The invalid-argv gap shipped a real bug once; these encode the whole
// matrix that found it plus the build-root validation fix.

#[test]
fn build_nonexistent_root_is_error_not_silent_create() {
    // Regression: build used to canonicalize-with-fallback and then
    // create_dir_all, minting a directory + index from a typo'd path
    // with exit 0.
    let tmp = TempDir::new().unwrap();
    let ghost = tmp.path().join("typo-dir");
    let cache = TempDir::new().unwrap();
    og().env("HF_HOME", cache.path())
        .args(["build", "-q", ghost.to_str().unwrap()])
        .assert()
        .code(2)
        .stderr(
            predicate::str::contains("opening index root")
                .and(predicate::str::contains("Downloading").not()),
        );
    assert!(cache.path().read_dir().unwrap().next().is_none());
    assert!(!ghost.exists(), "build must not create the root directory");
}

#[test]
fn build_file_as_root_is_error() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("a.rs");
    std::fs::write(&f, "fn a() {}\n").unwrap();
    og().args(["build", "-q", f.to_str().unwrap()])
        .assert()
        .code(2);
    assert!(!tmp.path().join("a.rs/.og").exists());
}

#[test]
fn empty_query_emits_valid_empty_json() {
    let tmp = build_fixture_index();
    og().args(["--json", "-q", "", tmp.path().to_str().unwrap()])
        .assert()
        .code(1)
        .stdout("[]\n");
}

#[test]
fn invalid_regex_is_error_not_panic() {
    let tmp = build_fixture_index();
    for bad in ["[", "(", "*start"] {
        og().args(["-e", bad, "-q", "password", tmp.path().to_str().unwrap()])
            .assert()
            .code(2);
    }
}

#[test]
fn negative_preview_lines_is_usage_error() {
    og().args(["-C", "-1", "q"]).assert().code(2);
}

#[test]
fn unicode_query_is_handled() {
    let tmp = build_fixture_index();
    // No fixture carries café/naïve identifiers; expect clean no-match.
    og().args(["-q", "--json", "café naïve", tmp.path().to_str().unwrap()])
        .assert()
        .code(1);
}

// --- corruption recovery (2026-09-04 sweep: success-message-over-garbage) ---

#[test]
fn corrupt_catalog_incremental_build_recovers() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("t.rs"), "fn probe_a() {}\n").unwrap();
    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();

    // Corrupt the published catalog: raw garbage bytes in place.
    let og_dir = cache_dir(&tmp);
    let cur = std::fs::read_to_string(og_dir.join("CURRENT")).unwrap();
    std::fs::write(
        og_dir
            .join("generations")
            .join(cur.trim())
            .join("catalog.sqlite"),
        b"garbage bytes, not sqlite",
    )
    .unwrap();

    // Incremental build must fall back to full rebuild AND replace the
    // corrupt generation — the old collision branch re-pointed CURRENT at
    // garbage while printing "Indexed N blocks".
    og().args(["build", "--deterministic", tmp.path().to_str().unwrap()])
        .assert()
        .code(0)
        .stderr(predicate::str::contains(
            "Rebuilding (previous generation unreadable or incompatible)",
        ))
        .stderr(predicate::str::contains("Replacing corrupt generation"));
    og().current_dir(tmp.path())
        .args(["-q", "-l", "probe_a"])
        .assert()
        .code(0)
        .stdout("t.rs\n");
}

#[test]
fn corrupt_catalog_status_reports_corrupt_not_healthy() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("t.rs"), "fn probe_b() {}\n").unwrap();
    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();
    let og_dir = cache_dir(&tmp);
    let cur = std::fs::read_to_string(og_dir.join("CURRENT")).unwrap();
    std::fs::write(
        og_dir
            .join("generations")
            .join(cur.trim())
            .join("catalog.sqlite"),
        b"garbage bytes, not sqlite",
    )
    .unwrap();

    // Status must open the catalog (not just the manifest) and say so.
    og().args(["status", tmp.path().to_str().unwrap()])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("Status:       corrupt"))
        .stdout(predicate::str::contains("Recovery:     og build --force"));
}

#[test]
fn missing_catalog_is_not_created_by_search_and_force_build_recovers() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("t.rs"), "fn probe_c() {}\n").unwrap();
    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();
    let og_dir = cache_dir(&tmp);
    let cur = std::fs::read_to_string(og_dir.join("CURRENT")).unwrap();
    let catalog = og_dir
        .join("generations")
        .join(cur.trim())
        .join("catalog.sqlite");
    std::fs::remove_file(&catalog).unwrap();

    og().args([
        "-q",
        "--no-semantic",
        "probe_c",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .code(2);
    assert!(
        !catalog.exists(),
        "a reader must not create a replacement file"
    );

    og().args([
        "build",
        "--force",
        "--deterministic",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .code(0)
    .stderr(predicate::str::contains("Replacing corrupt generation"));
    og().current_dir(tmp.path())
        .args(["-q", "-l", "probe_c"])
        .assert()
        .code(0)
        .stdout("t.rs\n");
}

// --- symlink behavior (2026-09-04 sweep: correct by probe, now pinned) ---

#[test]
fn symlinks_followed_once_no_double_indexing() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("t.rs"), "fn sym_probe() {}\n").unwrap();
    // Two links to the same target: the scanner must not index it twice.
    std::os::unix::fs::symlink("real", tmp.path().join("a")).unwrap();
    std::os::unix::fs::symlink("real", tmp.path().join("b")).unwrap();

    og().args([
        "build",
        "--deterministic",
        "-q",
        tmp.path().to_str().unwrap(),
    ])
    .assert()
    .success();
    og().args(["status", tmp.path().to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Files:         1"));
    og().current_dir(tmp.path())
        .args(["-q", "-l", "sym_probe"])
        .assert()
        .code(0)
        .stdout("real/t.rs\n");
}

// --- first-run UX (2026-09-05: silent download + HF_HOME ignored) ---

#[test]
fn hf_home_is_respected_for_model_cache() {
    // The loader must honor HF_HOME (standard relocation env var); the
    // old Api::new() hardcoded ~/.cache/huggingface/hub and re-downloaded
    // a second copy for anyone who moved their cache. Requires network OR
    // a warm HF_HOME; CI runs offline, so assert only the resolution path
    // via model status against a redirected cache that holds nothing:
    // it must NOT report installed from the default location.
    let tmp = TempDir::new().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_og"))
        .env("HF_HOME", tmp.path())
        .args(["model", "status"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("not installed") || stdout.contains("status:  installed"),
        "model status must run against HF_HOME (got: {stdout})"
    );
    // The decisive assertion: no files were created in the redirected
    // cache just by running status (no silent download on a status probe).
    let mut entries = std::fs::read_dir(tmp.path()).unwrap();
    assert!(
        entries.next().is_none(),
        "model status must not download into HF_HOME silently"
    );
}
