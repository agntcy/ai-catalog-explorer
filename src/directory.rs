// Copyright AGNTCY Contributors (https://github.com/agntcy)
// SPDX-License-Identifier: Apache-2.0

//! Reads an imported AI Catalog from Directory.
//!
//! `dirctl import` stores the catalog document on the OASF record, in the
//! `integration/ai_catalog` module. Discover uses that document when the index
//! record has a CID. When Directory does not answer, or it has no record for
//! that CID, the catalog is requested from its URL instead.

use std::time::Duration;

use agntcy_dir::Client;
use agntcy_dir::models::core_v1::{Record, RecordRef};

/// Same ceiling as an HTTP catalog body.
const MAX_CATALOG_BYTES: usize = 10 * 1024 * 1024;
const PULL_TIMEOUT: Duration = Duration::from_secs(10);
const MODULE: &str = "integration/ai_catalog";

/// Whether `DIRECTORY_CLIENT_SERVER_ADDRESS` names a server, and the client for it.
///
/// The SDK otherwise connects to `127.0.0.1:8888`. An unset or blank variable
/// leaves Directory off: the flag is false and there is no client. A set address
/// that cannot be used is logged, and the flag stays true so a later lookup can
/// say Directory did not answer.
pub async fn client_from_env() -> (bool, Option<Client>) {
    if !server_address_is_set(
        std::env::var("DIRECTORY_CLIENT_SERVER_ADDRESS")
            .ok()
            .as_deref(),
    ) {
        return (false, None);
    }
    match Client::from_env().await {
        Ok(client) => (true, Some(client)),
        Err(error) => {
            eprintln!(
                "warning: Directory client is not available: {}",
                one_line(&error.to_string())
            );
            (true, None)
        }
    }
}

/// `DIRECTORY_CLIENT_SERVER_ADDRESS` opts in. Blank is the same as unset.
fn server_address_is_set(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

/// Why a catalog document was not returned.
pub enum PullFailure {
    /// Directory did not answer. The catalog can be requested from its URL.
    Unavailable,
    /// Directory answered that it has no record for this CID. The catalog can
    /// be requested from its URL.
    Missing,
    /// Directory answered, and the catalog was not returned for another reason.
    Rejected(String),
}

/// Pulls the catalog document stored for `cid`.
///
/// `cid` must be the short token this process stored. The Directory address
/// comes from the client configuration, not from the request.
pub async fn pull_catalog(client: &Client, cid: &str) -> Result<Vec<u8>, PullFailure> {
    if !is_cid(cid) {
        return Err(PullFailure::Rejected(
            "the stored Directory identifier is not a CID".into(),
        ));
    }
    let pulled = match tokio::time::timeout(
        PULL_TIMEOUT,
        client.pull(vec![RecordRef {
            cid: cid.to_string(),
        }]),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            eprintln!("warning: Directory did not answer in time");
            return Err(PullFailure::Unavailable);
        }
    };
    let records = pulled.map_err(classify)?;
    let record = pulled_record(&records)?;
    catalog_bytes(record).map_err(PullFailure::Rejected)
}

/// One pulled record. None means the CID is not in Directory.
fn pulled_record(records: &[Record]) -> Result<&Record, PullFailure> {
    match records {
        [record] => Ok(record),
        [] => Err(PullFailure::Missing),
        _ => Err(PullFailure::Rejected(
            "Directory returned more than one record.".into(),
        )),
    }
}

/// A connection or authentication failure means Directory is not available.
/// A missing record is also a reason to request the catalog from its URL.
/// Any other answer is kept, so a record that cannot be read is not replaced.
fn classify(error: agntcy_dir::Error) -> PullFailure {
    let detail = one_line(&error.to_string());
    eprintln!("warning: Directory pull failed: {detail}");
    if is_unavailable(&error) {
        PullFailure::Unavailable
    } else if is_missing(&error) {
        PullFailure::Missing
    } else {
        PullFailure::Rejected("Could not read this catalog from Directory.".into())
    }
}

/// Directory said this CID is not stored. The gRPC status text is
/// "Some requested entity was not found", and the server message says
/// "not found" as well.
fn is_missing(error: &agntcy_dir::Error) -> bool {
    error.to_string().to_ascii_lowercase().contains("not found")
}

fn is_unavailable(error: &agntcy_dir::Error) -> bool {
    match error {
        agntcy_dir::Error::Transport(_)
        | agntcy_dir::Error::Auth(_)
        | agntcy_dir::Error::Config(_) => true,
        agntcy_dir::Error::Rpc { source, .. } => {
            let text = source.to_string().to_ascii_lowercase();
            text.contains("unavailable")
                || text.contains("deadline exceeded")
                || text.contains("timed out")
                || text.contains("connect")
        }
        _ => false,
    }
}

/// The AI Catalog document embedded in an imported record.
fn catalog_bytes(record: &Record) -> Result<Vec<u8>, String> {
    let value = serde_json::to_value(record).map_err(|error| {
        eprintln!(
            "warning: Directory record could not be read: {}",
            one_line(&error.to_string())
        );
        "The Directory record could not be read.".to_string()
    })?;
    let modules = value
        .pointer("/data/modules")
        .and_then(|modules| modules.as_array())
        .ok_or("The Directory record has no modules.")?;
    let document = modules
        .iter()
        .find(|module| module.get("name").and_then(|name| name.as_str()) == Some(MODULE))
        .and_then(|module| module.pointer("/artifact/json"))
        .filter(|document| document.is_object())
        .ok_or("The Directory record has no AI Catalog document.")?;
    // A protobuf Struct stores every number as a float, so an attestation
    // `size` of `4741` comes back as `4741.0`. That field is the catalog
    // model's only integer. Other numbers stay as they were.
    let mut document = document.clone();
    write_attestation_sizes_as_integers(&mut document);
    let bytes = serde_json::to_vec(&document).map_err(|error| {
        eprintln!(
            "warning: Directory catalog could not be encoded: {}",
            one_line(&error.to_string())
        );
        "The Directory record could not be read.".to_string()
    })?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err("The catalog document is too large.".into());
    }
    Ok(bytes)
}

/// Writes each attestation `size` as an integer when the float is a whole number.
/// A fractional `size`, and every other number, stays a float.
fn write_attestation_sizes_as_integers(value: &mut serde_json::Value) {
    let serde_json::Value::Object(fields) = value else {
        if let serde_json::Value::Array(items) = value {
            for item in items {
                write_attestation_sizes_as_integers(item);
            }
        }
        return;
    };
    if let Some(serde_json::Value::Array(attestations)) = fields.get_mut("attestations") {
        for attestation in attestations {
            write_one_attestation_size(attestation);
            write_attestation_sizes_as_integers(attestation);
        }
    }
    for (key, item) in fields.iter_mut() {
        if key != "attestations" {
            write_attestation_sizes_as_integers(item);
        }
    }
}

fn write_one_attestation_size(attestation: &mut serde_json::Value) {
    let Some(fields) = attestation.as_object_mut() else {
        return;
    };
    let Some(serde_json::Value::Number(number)) = fields.get_mut("size") else {
        return;
    };
    if let Some(whole) = whole_u64(number) {
        *number = whole;
    }
}

/// The `u64` a float encodes exactly, when it is a non-negative whole number.
fn whole_u64(number: &serde_json::Number) -> Option<serde_json::Number> {
    let float = number.as_f64()?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 {
        return None;
    }
    let unsigned = float as u64;
    (unsigned as f64 == float).then(|| unsigned.into())
}

/// A Directory CID is one short ASCII token. Anything else is not requested.
fn is_cid(value: &str) -> bool {
    (1..=128).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// One log line, with control characters turned into spaces.
pub fn one_line(text: &str) -> String {
    let mut flat = String::new();
    for c in text.chars().take(400) {
        if c.is_control() {
            if !flat.ends_with(' ') {
                flat.push(' ');
            }
        } else {
            flat.push(c);
        }
    }
    flat
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(data: serde_json::Value) -> Record {
        serde_json::from_value(json!({ "data": data })).expect("record")
    }

    #[test]
    fn the_catalog_document_comes_from_the_ai_catalog_module() {
        let record = record(json!({
            "name": "Example",
            "modules": [{
                "name": "integration/ai_catalog",
                "artifact": {
                    "media_type": "application/ai-catalog+json",
                    "json": {
                        "specVersion": "1.0",
                        "host": {"displayName": "Example"},
                        "entries": []
                    }
                }
            }]
        }));

        let bytes = catalog_bytes(&record).unwrap();
        let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["specVersion"], "1.0");
        assert_eq!(document["host"]["displayName"], "Example");
        assert!(document["entries"].as_array().unwrap().is_empty());
    }

    #[test]
    fn an_attestation_size_float_becomes_an_integer() {
        let record = record(json!({
            "modules": [{
                "name": "integration/ai_catalog",
                "artifact": {
                    "json": {
                        "specVersion": "1.0",
                        "host": {"displayName": "Example"},
                        "entries": [{
                            "identifier": "urn:example:a",
                            "type": "application/json",
                            "url": "https://example.invalid/a",
                            "size": 10.0,
                            "trustManifests": [{
                                "attestations": [{
                                    "type": "note",
                                    "uri": "https://example.invalid/note",
                                    "size": 4741.0,
                                    "score": 2.0
                                }]
                            }]
                        }]
                    }
                }
            }]
        }));

        let bytes = catalog_bytes(&record).unwrap();
        let text = str::from_utf8(&bytes).unwrap();
        assert!(text.contains("\"size\":4741"), "{text}");
        assert!(!text.contains("4741.0"), "{text}");
        assert!(text.contains("\"size\":10.0"), "{text}");
        assert!(text.contains("\"score\":2.0"), "{text}");

        let catalog = ai_catalog::parse_slice(&bytes).expect("catalog");
        assert_eq!(
            catalog.entries[0].trust_manifests[0].attestations[0].size,
            Some(4741)
        );
    }

    #[test]
    fn a_record_without_the_module_is_refused() {
        let record = record(json!({
            "modules": [{ "name": "runtime/a2a", "artifact": { "json": { "name": "x" } } }]
        }));

        let error = catalog_bytes(&record).unwrap_err();
        assert!(error.contains("no AI Catalog"), "{error}");
    }

    #[test]
    fn the_directory_address_must_be_set() {
        assert!(!server_address_is_set(None));
        assert!(!server_address_is_set(Some("")));
        assert!(!server_address_is_set(Some("  ")));
        assert!(server_address_is_set(Some("dir.example.com:443")));
    }

    #[test]
    fn a_connection_failure_means_directory_is_unavailable() {
        assert!(is_unavailable(&agntcy_dir::Error::Auth("no token".into())));
        assert!(is_unavailable(&agntcy_dir::Error::Config(
            "bad address".into()
        )));
    }

    #[test]
    fn a_missing_record_can_fall_back() {
        let failure = classify(agntcy_dir::Error::InvalidArgument(
            "record not found".into(),
        ));
        assert!(matches!(failure, PullFailure::Missing));
        assert!(matches!(pulled_record(&[]), Err(PullFailure::Missing)));
    }

    #[test]
    fn another_pull_error_is_kept() {
        let failure = classify(agntcy_dir::Error::InvalidArgument("bad record".into()));
        match failure {
            PullFailure::Rejected(message) => {
                assert!(message.contains("Could not read"), "{message}")
            }
            PullFailure::Unavailable | PullFailure::Missing => {
                panic!("only a missing record should fall back")
            }
        }
    }

    #[test]
    fn a_cid_is_one_short_token() {
        assert!(is_cid("bafyexample"));
        assert!(!is_cid(""));
        assert!(!is_cid("not a cid"));
        assert!(!is_cid(&"a".repeat(129)));
    }
}
