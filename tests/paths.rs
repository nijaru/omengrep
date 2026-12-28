use std::fs;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::tempdir;

fn search(root: &Path, args: &[&str]) -> Vec<Value> {
    let out = Command::cargo_bin("og")
        .unwrap()
        .current_dir(root)
        .env("OG_CACHE_DIR", root.join("cache"))
        .env_remove("OG_AUTO_BUILD")
        .args(["--no-semantic", "--json", "needle"])
        .args(args)
        .write_stdin("needle from stdin")
        .assert()
        .success();
    serde_json::from_slice(&out.get_output().stdout).unwrap()
}

#[test]
fn paths_share_one_limit_without_collapsing_matching_basenames() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for name in ["a", "b"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("a/lib.rs"), "fn other() { needle(); }").unwrap();
    fs::write(root.join("b/lib.rs"), "fn needle() {}").unwrap();
    let hits = search(root, &["a", "b", "a/lib.rs", "./a"]);
    assert_eq!(hits.len(), 2);
    assert_ne!(hits[0]["root"], hits[1]["root"]);
    assert!(hits.iter().all(|hit| hit["file"] == "lib.rs"));
    let top = search(root, &["a", "b", "-n", "1"]);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0]["name"], "needle");
    let mixed = search(root, &["b/lib.rs", "-", "-"]);
    assert_eq!(mixed.len(), 2);
    assert!(mixed.iter().any(|hit| hit["file"] == "-"));
}

#[test]
fn shared_index_ranks_the_union_before_limiting() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for path in ["a", "b", "other"] {
        fs::create_dir_all(root.join("project").join(path)).unwrap();
    }
    fs::write(
        root.join("project/a/weak.txt"),
        "a needle in a very large haystack",
    )
    .unwrap();
    fs::write(root.join("project/b/strong.txt"), "needle needle needle").unwrap();
    fs::write(root.join("project/other/lib.rs"), "fn needle() {}").unwrap();
    let expected = search(root, &["project", "-g", "*.txt"]);
    assert_eq!(expected.len(), 2);
    assert!(
        expected[0]["file"]
            .as_str()
            .unwrap()
            .ends_with("strong.txt")
    );
    for paths in [
        ["project/a", "project/b", "project/b/strong.txt"],
        ["project/b/strong.txt", "project/a", "project/b"],
    ] {
        assert_eq!(search(root, &paths), expected);
        assert_eq!(
            search(root, &[paths[0], paths[1], "-n", "1"]),
            expected[..1]
        );
    }

    fs::create_dir(root.join("second")).unwrap();
    fs::write(root.join("second/lib.rs"), "fn needle() {}").unwrap();
    let separate = search(root, &["second"]);
    let mixed = search(root, &["project/a", "second", "project/b"]);
    assert_eq!(mixed[0], separate[0]);
    assert_eq!(mixed[1..], expected);
}

#[test]
fn sibling_paths_refresh_together_after_edits_deletes_and_ignore_changes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let project = root.join("project");
    for path in ["a", "b"] {
        fs::create_dir_all(project.join(path)).unwrap();
        fs::write(project.join(path).join("old.txt"), "needle").unwrap();
    }
    assert_eq!(search(root, &["project"]).len(), 2);
    fs::remove_file(project.join("a/old.txt")).unwrap();
    fs::write(project.join("a/new.txt"), "needle").unwrap();
    fs::write(project.join("b/old.txt"), "updated needle").unwrap();
    fs::write(project.join("b/ignored.txt"), "needle").unwrap();
    fs::write(project.join(".ignore"), "b/ignored.txt\n").unwrap();
    let paths = ["project/a", "project/b"];
    let hits = search(root, &paths);
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .any(|h| h["file"].as_str().unwrap().ends_with("new.txt"))
    );
    assert!(hits.iter().any(|h| h["content"] == "updated needle"));
    fs::remove_file(project.join(".ignore")).unwrap();
    assert_eq!(search(root, &paths).len(), 3);
}

#[test]
fn walk_overrides_are_temporary_and_globs_compose() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("project");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::write(dir.join(".ignore"), "ignored.txt\n").unwrap();
    for file in [
        "normal.txt",
        "ignored.txt",
        ".hidden.md",
        ".env.local",
        ".git/config",
    ] {
        fs::write(dir.join(file), "needle").unwrap();
    }
    let ordinary = search(root, &["project"]);
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0]["file"], "normal.txt");
    assert_eq!(search(root, &["project", "--hidden"]).len(), 2);
    assert_eq!(search(root, &["project", "--no-ignore"]).len(), 2);
    assert_eq!(
        search(root, &["project", "--hidden", "--no-ignore"]).len(),
        3
    );
    assert_eq!(
        search(root, &["project/.hidden.md", "--hidden"])[0]["file"],
        ".hidden.md"
    );
    let hits = search(
        root,
        &[
            "project",
            "--hidden",
            "--no-ignore",
            "-g",
            "*.txt",
            "-g",
            "*.md",
            "-g",
            "!ignored*",
        ],
    );
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit["file"] != "ignored.txt"));
    assert_eq!(ordinary, search(root, &["project"]));
}
