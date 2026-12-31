//! EV-02: every registry setting names the test that proves its non-default
//! behaviour (docs/cli/configuration/setting-proofs.json), and that test exists.
use linguist_config::coverage::ROWS;
use serde_json::Value;
use std::collections::BTreeSet;

fn root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn proofs() -> Value {
    let path = root().join("docs/cli/configuration/setting-proofs.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn every_setting_is_proven_or_listed_as_unproven_with_a_reason() {
    let doc = proofs();
    let proven = doc["proofs"].as_object().unwrap();
    let unproven = doc["unproven"].as_object().unwrap();
    let rows: BTreeSet<&str> = ROWS.iter().map(|row| row.key).collect();
    let listed: BTreeSet<&str> = proven
        .keys()
        .chain(unproven.keys())
        .map(String::as_str)
        .collect();
    assert_eq!(
        listed, rows,
        "proof map must list exactly the registry rows"
    );
    for key in proven.keys() {
        assert!(
            !unproven.contains_key(key),
            "{key} is both proven and unproven"
        );
    }
    for (key, reason) in unproven {
        assert!(
            reason.as_str().is_some_and(|r| r.len() > 20),
            "{key} needs a reason"
        );
    }
}

#[test]
fn every_named_proof_test_exists() {
    let doc = proofs();
    for (key, test) in doc["proofs"].as_object().unwrap() {
        let test = test.as_str().unwrap();
        let (path, name) = test.split_once("::").expect("path::fn");
        let source = std::fs::read_to_string(root().join(path))
            .unwrap_or_else(|e| panic!("{key}: {path}: {e}"));
        assert!(
            source.contains(&format!("fn {name}(")),
            "{key}: no fn {name} in {path}"
        );
    }
}
