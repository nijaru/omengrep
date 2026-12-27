use std::process::Command;

use anyhow::Result;
use omengrep::types::SearchResult;

#[test]
#[ignore = "requires DENSE_DIR and ORT_DYLIB_PATH"]
fn exact_hits_are_unique_and_only_changed_documents_are_encoded() -> Result<()> {
    let source = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let file = source.path().join("demo.rs");
    let search = |encoded| -> Result<Vec<SearchResult>> {
        let result = Command::new(env!("CARGO_BIN_EXE_og-dense"))
            .env("OG_CACHE_DIR", cache.path())
            .args(["--json", "read_config"])
            .arg(source.path())
            .output()?;
        let status = String::from_utf8(result.stderr)?;
        assert!(result.status.success(), "{status}");
        assert!(
            status.contains(&format!("({encoded} embedded)")),
            "{status}"
        );
        let hits: Vec<SearchResult> = serde_json::from_slice(&result.stdout)?;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].name, "read_config");
        assert_eq!(hits[1].name, "save_config");
        Ok(hits)
    };
    std::fs::write(&file, "fn read_config() {}\nfn save_config() {}\n")?;
    assert_eq!(search(2)?[0].line, 1);
    search(0)?;
    std::fs::write(
        &file,
        "fn save_config() { flush(); }\nfn read_config() {}\n",
    )?;
    assert_eq!(search(1)?[0].line, 2);
    Ok(())
}
