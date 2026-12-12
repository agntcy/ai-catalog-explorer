// Copyright AGNTCY Contributors (https://github.com/agntcy)
// SPDX-License-Identifier: Apache-2.0

//! Imports a fetched AI Catalog document with the `dirctl` executable.
//!
//! `dirctl` is not linked into this binary. Catalogs are imported only when
//! `DIRCTL_PATH` names the executable. An unset or blank variable leaves
//! import off, and `PATH` is not searched for `dirctl`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::Deserialize;

/// The `dirctl` binary named by `DIRCTL_PATH`.
///
/// `Ok(None)` means import is off. `Err` means the variable is set but that
/// executable cannot be run.
pub fn locate() -> Result<Option<PathBuf>, String> {
    let configured = std::env::var("DIRCTL_PATH").ok();
    let path = std::env::var_os("PATH");
    locate_in(configured.as_deref(), path.as_deref())
}

fn locate_in(configured: Option<&str>, path: Option<&OsStr>) -> Result<Option<PathBuf>, String> {
    let Some(value) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let binary = PathBuf::from(value);
    if binary.components().count() == 1 {
        return search_path(path, value).map(Some).ok_or_else(|| {
            format!("warning: dirctl was not found at {value}; catalogs will not be imported")
        });
    }
    if is_runnable(&binary) {
        Ok(Some(binary))
    } else {
        Err(format!(
            "warning: dirctl was not found at {}; catalogs will not be imported",
            binary.display()
        ))
    }
}

/// Writes `bytes` to `file`, imports that one catalog, and removes the file.
///
/// The returned CID is the one `dirctl` wrote. The file is removed after the
/// import finishes, whether that import returned a CID or failed.
pub fn import_document(bin: &Path, file: Option<PathBuf>, bytes: &[u8]) -> Result<String, String> {
    let Some(file) = file else {
        return Err("the index has no directory for catalog documents".into());
    };
    let parent = file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    std::fs::write(&file, bytes)
        .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    let imported = run(bin, &file);
    // The CID is already known. A file that cannot be removed does not undo the import.
    if let Err(error) = std::fs::remove_file(&file)
        && imported.is_ok()
    {
        eprintln!("warning: cannot remove {}: {error}", file.display());
    }
    imported
}

fn search_path(path: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path).find_map(|dir| {
        let candidate = dir.join(name);
        is_runnable(&candidate).then_some(candidate)
    })
}

fn is_runnable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Importer config passed to `dirctl`.
///
/// Without `--config`, `dirctl` loads `~/.agntcy/dir/import.config.yaml` or its
/// built-in LLM enricher. Both require the `dir-mcp` binary, and that binary
/// is not part of this import. Extractor enrichment uses the assets from
/// `dirctl init` instead.
const EXTRACTOR_CONFIG: &str = "\
type: ai-catalog
enricher:
  extractor: {}
";

/// One JSONL row from `dirctl import --output jsonl`.
///
/// `cid` is present for an imported or skipped record. A failed record has
/// `error` and no CID.
#[derive(Deserialize)]
struct ImportRow {
    #[serde(default)]
    cid: Option<String>,
    #[serde(default, rename = "importStatus")]
    status: String,
    #[serde(default)]
    error: String,
}

/// Runs `dirctl import` on one AI Catalog JSON file and returns its CID.
///
/// One file is one catalog, so the run is one record. `--output jsonl` writes
/// that record on stdout. An imported record and a skipped record both carry
/// the catalog's CID, so an existing record does not need `--force`. No CID
/// means the import failed.
fn run(bin: &Path, catalog: &Path) -> Result<String, String> {
    let config = catalog.with_extension("import.yaml");
    std::fs::write(&config, EXTRACTOR_CONFIG)
        .map_err(|error| format!("cannot write {}: {error}", config.display()))?;
    let output = Command::new(bin)
        .arg("import")
        .arg("--config")
        .arg(&config)
        .arg("--type")
        .arg("ai-catalog")
        .arg("--file-path")
        .arg(catalog)
        .arg("--output")
        .arg("jsonl")
        .output();
    let _ = std::fs::remove_file(&config);
    let output = output.map_err(|error| format!("cannot run {}: {error}", bin.display()))?;
    // A CID is a completed import. Exit status alone is not: a failed catalog
    // can still exit 0, with the reason on the console.
    let body = String::from_utf8_lossy(&output.stdout);
    cid_from_output(&body).map_err(|reason| describe_failure(&reason, &output))
}

/// The CID from one `--output jsonl` stream.
///
/// `dirctl` writes one JSON object per record. Success is exactly one row
/// whose status is `imported` or `skipped` and whose `cid` is one token. An
/// empty stream, a failed row, or more than one row is a failed import.
fn cid_from_output(body: &str) -> Result<String, String> {
    // One catalog is one short row. A larger stream is not that result.
    const MAX_RESULT_BYTES: usize = 64 * 1024;
    if body.len() > MAX_RESULT_BYTES {
        return Err("dirctl import wrote no CID".into());
    }
    let lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 1 {
        return Err(if lines.is_empty() {
            "dirctl import wrote no CID".into()
        } else {
            format!(
                "dirctl import wrote {} records for one catalog",
                lines.len()
            )
        });
    }
    let row: ImportRow = match serde_json::from_str(lines[0]) {
        Ok(row) => row,
        Err(_) => return Err("dirctl import wrote no CID".into()),
    };
    if matches!(row.status.as_str(), "imported" | "skipped")
        && let Some(cid) = row.cid.as_deref()
        && is_cid(cid)
    {
        return Ok(cid.to_string());
    }
    let detail = brief(row.error.as_bytes());
    if detail.is_empty() {
        Err("dirctl import wrote no CID".into())
    } else {
        Err(format!("dirctl import failed: {detail}"))
    }
}

/// A Directory CID is one short ASCII token. Anything else is not stored.
fn is_cid(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn describe_failure(reason: &str, output: &Output) -> String {
    let mut message = reason.to_string();
    if reason.starts_with("dirctl import") {
        let stderr = brief(&output.stderr);
        let detail = if stderr.is_empty() {
            brief(&output.stdout)
        } else {
            stderr
        };
        if !detail.is_empty() {
            message = format!("{message}: {detail}");
        }
    }
    if !output.status.success() {
        message = format!("{message}; dirctl import exited with {}", output.status);
    }
    message
}

/// One log line, capped, with control characters turned into spaces.
fn brief(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut flat = String::new();
    for c in text.chars() {
        if c.is_control() {
            if !flat.ends_with(' ') {
                flat.push(' ');
            }
        } else {
            flat.push(c);
        }
    }
    let text = flat.trim();
    const MAX: usize = 400;
    if text.len() <= MAX {
        return text.to_string();
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SCRATCH: AtomicU64 = AtomicU64::new(0);

    fn scratch() -> PathBuf {
        let n = SCRATCH.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ace-import-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // A child process writes the script, so this process never holds it open
    // for writing. If it did, a test running in parallel could fork at that
    // moment, its child would inherit the descriptor, and running the script
    // before that child execs fails on Linux with "Text file busy" (ETXTBSY).
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let status = Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
                "sh",
                body,
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "could not write {}", path.display());
        path
    }

    #[test]
    fn a_missing_dirctl_is_reported() {
        let missing = locate_in(Some("/no/such/dirctl"), None).unwrap_err();
        assert!(missing.contains("/no/such/dirctl"), "{missing}");
        let unset = locate_in(None, Some(OsStr::new("/no/such/path"))).unwrap();
        assert!(unset.is_none());
    }

    #[test]
    fn import_runs_only_when_dirctl_path_is_set() {
        let dir = scratch();
        let bin = script(&dir, "dirctl", "#!/bin/sh\nexit 0\n");
        let unset = locate_in(None, Some(dir.as_os_str())).unwrap();
        assert!(unset.is_none());
        let blank = locate_in(Some("  "), Some(dir.as_os_str())).unwrap();
        assert!(blank.is_none());
        let explicit = locate_in(Some(bin.to_str().unwrap()), None)
            .unwrap()
            .unwrap();
        assert_eq!(explicit, bin);
        let named = locate_in(Some("dirctl"), Some(dir.as_os_str()))
            .unwrap()
            .unwrap();
        assert_eq!(named, bin);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_catalog_is_imported_and_its_cid_is_kept() {
        let dir = scratch();
        let bin = script(
            &dir,
            "dirctl",
            "#!/bin/sh\n\
             prev=\n\
             force=\n\
             seen=\n\
             jsonl=\n\
             for arg in \"$@\"; do\n\
               case \"$prev\" in\n\
                 --output) test \"$arg\" = jsonl && jsonl=yes ;;\n\
                 --config) cfg=$arg ;;\n\
               esac\n\
               case \"$arg\" in\n\
                 --force) force=yes ;;\n\
                 ai-catalog) seen=yes ;;\n\
               esac\n\
               prev=$arg\n\
             done\n\
             test \"$seen\" = yes || exit 2\n\
             test -z \"$force\" || exit 2\n\
             test \"$jsonl\" = yes || exit 2\n\
             grep -q extractor \"$cfg\" || exit 2\n\
             printf '%s\\n' '{\"index\":0,\"cid\":\"bafyimported\",\"importStatus\":\"imported\"}'\n",
        );
        let file = dir.join("catalogs").join("example.com.json");

        let cid = import_document(&bin, Some(file.clone()), b"{\"specVersion\":\"1.0\"}").unwrap();

        assert_eq!(cid, "bafyimported");
        assert!(!file.exists());
        assert!(!file.with_extension("import.yaml").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_import_removes_the_catalog_file() {
        let dir = scratch();
        let bin = script(
            &dir,
            "dirctl",
            "#!/bin/sh\necho 'enricher unavailable' >&2\nexit 1\n",
        );
        let file = dir.join("catalogs").join("example.com.json");

        let error = import_document(&bin, Some(file.clone()), b"{\"new\":true}").unwrap_err();

        assert!(error.contains("enricher unavailable"), "{error}");
        assert!(!file.exists());
        assert!(!file.with_extension("import.yaml").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_record_without_a_cid_is_skipped() {
        let dir = scratch();
        let bin = script(
            &dir,
            "dirctl",
            "#!/bin/sh\necho 'missing host' >&2\nexit 0\n",
        );
        let file = dir.join("catalogs").join("example.com.json");

        let error = import_document(&bin, Some(file.clone()), b"{\"new\":true}").unwrap_err();

        assert!(error.contains("missing host"), "{error}");
        assert!(!error.contains("bafy"), "{error}");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_written_cid_is_kept_when_dirctl_exits_after_writing_it() {
        let dir = scratch();
        let bin = script(
            &dir,
            "dirctl",
            "#!/bin/sh\n\
             printf '%s\\n' '{\"index\":0,\"cid\":\"bafyimported\",\"importStatus\":\"imported\"}'\n\
             exit 1\n",
        );
        let file = dir.join("catalogs").join("example.com.json");

        let cid = import_document(&bin, Some(file.clone()), b"{\"specVersion\":\"1.0\"}").unwrap();

        assert_eq!(cid, "bafyimported");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_jsonl_row_supplies_the_cid() {
        let cid = cid_from_output(
            "{\"index\":0,\"cid\":\"bafyimported\",\"importStatus\":\"imported\"}\n",
        )
        .unwrap();
        assert_eq!(cid, "bafyimported");

        let skipped = cid_from_output(
            "  {\"index\":0,\"cid\":\"bafyskipped\",\"importStatus\":\"skipped\"}  \n",
        )
        .unwrap();
        assert_eq!(skipped, "bafyskipped");

        let missing = cid_from_output("").unwrap_err();
        assert!(missing.contains("no CID"), "{missing}");

        let many = cid_from_output(
            "{\"index\":0,\"cid\":\"bafyone\",\"importStatus\":\"imported\"}\n\
             {\"index\":1,\"cid\":\"bafytwo\",\"importStatus\":\"imported\"}\n",
        )
        .unwrap_err();
        assert!(many.contains("2 records"), "{many}");

        let junk = cid_from_output("bafyimported\n").unwrap_err();
        assert!(junk.contains("no CID"), "{junk}");

        let failed = cid_from_output(
            "{\"index\":0,\"importStatus\":\"failed\",\"error\":\"missing host\"}\n",
        )
        .unwrap_err();
        assert!(failed.contains("missing host"), "{failed}");

        let preview =
            cid_from_output("{\"index\":0,\"cid\":\"bafypreview\",\"importStatus\":\"preview\"}\n")
                .unwrap_err();
        assert!(preview.contains("no CID"), "{preview}");

        let skipped_without_cid = cid_from_output(
            "{\"index\":0,\"importStatus\":\"skipped\",\"error\":\"could not calculate the CID\"}\n",
        )
        .unwrap_err();
        assert!(
            skipped_without_cid.contains("could not calculate the CID"),
            "{skipped_without_cid}"
        );
    }
}
