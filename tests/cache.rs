use std::fs;
use std::path::Path;

use assert_cmd::Command;
use omengrep::index;
use predicates::str::contains;
use tempfile::tempdir;

fn og(root: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("og").unwrap();
    cmd.current_dir(root)
        .env_remove("OG_CACHE_DIR")
        .env_remove("OG_AUTO_BUILD")
        .env("XDG_CACHE_HOME", cache);
    cmd
}

#[test]
fn only_the_selected_user_cache_is_authoritative() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project");
    let legacy = root.join(".og");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("CURRENT"), "untrusted").unwrap();
    fs::write(root.join("a.txt"), "needle").unwrap();
    let cache = tmp.path().join("xdg");
    let cmd = || og(&root, &cache);
    for action in ["status", "clean"] {
        cmd()
            .arg(action)
            .assert()
            .success()
            .stdout(contains("No index"));
    }
    assert!(!cache.exists());
    cmd().args(["--no-semantic", "needle"]).assert().success();
    let dir = fs::read_dir(cache.join("omengrep"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(dir.join("CURRENT").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    cmd()
        .arg("status")
        .assert()
        .success()
        .stdout(contains(dir.display().to_string()));
    cmd()
        .env("OG_CACHE_DIR", tmp.path().join("different"))
        .arg("status")
        .assert()
        .success()
        .stdout(contains("No index"));
    cmd().arg("clean").assert().success();
    assert!(!dir.join("CURRENT").exists());
    assert_eq!(
        fs::read_to_string(legacy.join("CURRENT")).unwrap(),
        "untrusted"
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
}

#[test]
fn nearest_published_root_wins_even_after_clean() {
    let tmp = tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let root = tmp.path().join("project");
    let nested = root.join("nested");
    let deep = nested.join("deep");
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("a.txt"), "needle").unwrap();
    for path in [&root, &nested] {
        og(path, &cache)
            .args(["build", "--no-semantic"])
            .assert()
            .success();
    }
    for path in [&nested, &root] {
        let path = path.canonicalize().unwrap();
        og(&deep, &cache)
            .arg("status")
            .assert()
            .success()
            .stdout(contains(format!("Index root:    {}\n", path.display())));
        og(&nested, &cache).arg("clean").assert().success();
    }
    og(&deep, &cache)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("No index"));
}

#[test]
fn clean_after_move_only_removes_the_former_root() {
    let tmp = tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let parent = tmp.path().join("project");
    let old = parent.join("nested").join("src");
    let new = parent.join("moved");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("sample.txt"), "needle").unwrap();
    for root in [&parent, &old] {
        og(root, &cache)
            .args(["build", "--no-semantic"])
            .assert()
            .success();
    }
    fs::rename(parent.join("nested"), &new).unwrap();
    let new = new.join("src");
    og(&new, &cache)
        .args(["build", "--no-semantic"])
        .assert()
        .success();
    og(&parent, &cache)
        .arg("clean")
        .arg(&old)
        .assert()
        .success()
        .stdout(contains("Removed index data"));
    for root in [&parent, &new] {
        og(root, &cache)
            .arg("status")
            .assert()
            .success()
            .stdout(contains(format!(
                "Index root:    {}\n",
                root.canonicalize().unwrap().display()
            )));
    }
    fs::create_dir_all(&old).unwrap();
    og(&old, &cache)
        .arg("status")
        .assert()
        .success()
        .stdout(contains(format!(
            "Index root:    {}\n",
            parent.canonicalize().unwrap().display()
        )));
}

#[test]
fn ephemeral_snapshot_never_publishes_to_the_user_cache() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("input");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "private input").unwrap();
    let cache = tmp.path().join("cache");
    for args in [["private", "a.txt"], ["private", "--hidden"]] {
        og(&root, &cache)
            .arg("--no-semantic")
            .args(args)
            .assert()
            .success();
    }
    assert!(!cache.exists());
}

#[cfg(unix)]
#[test]
fn symlink_alias_reuses_the_canonical_cache() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("real");
    let alias = tmp.path().join("alias");
    let cache = tmp.path().join("cache");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "needle").unwrap();
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    og(tmp.path(), &cache)
        .args(["build", "--no-semantic", "alias"])
        .assert()
        .success();
    og(&root, &cache)
        .env("OG_AUTO_BUILD", "0")
        .args(["--no-semantic", "needle"])
        .assert()
        .success();
    assert_eq!(
        index::cache_dir(&root).unwrap(),
        index::cache_dir(&alias).unwrap()
    );
}

#[test]
fn foreign_generation_is_rejected_and_rebuilt_without_overwriting_it() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project");
    let cache = tmp.path().join("cache");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "needle").unwrap();
    let build = || {
        og(&root, &cache)
            .args(["build", "--no-semantic"])
            .assert()
            .success();
    };
    build();
    let dir = fs::read_dir(cache.join("omengrep"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let current = || fs::read_to_string(dir.join("CURRENT")).unwrap();
    let original = current();
    let manifest = dir
        .join("generations")
        .join(&original)
        .join("manifest.json");
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    json["root"] = "wrong".into();
    let bytes = serde_json::to_vec(&json).unwrap();
    fs::write(&manifest, &bytes).unwrap();
    og(&root, &cache)
        .arg("status")
        .assert()
        .code(2)
        .stdout(contains("different root"));
    build();
    assert_ne!(original, current());
    assert_eq!(fs::read(manifest).unwrap(), bytes);
    og(&root, &cache)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("up to date"));
}

#[test]
fn nested_cache_is_rejected_before_creating_any_files() {
    let tmp = tempdir().unwrap();
    let cache = tmp.path().join("cache");
    og(tmp.path(), &cache)
        .args(["build", "--no-semantic"])
        .assert()
        .code(2)
        .stderr(contains("outside the index root"));
    assert!(!cache.exists());
}
