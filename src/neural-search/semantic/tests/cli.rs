use std::fs;
use std::process::{Command, Output};

fn search(flags: &[&str], query: &str) -> Output {
    let fixture = tempfile::tempdir().unwrap();
    for name in ["home", "scope", "tmp"] {
        fs::create_dir(fixture.path().join(name)).unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_metis_semantic"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", fixture.path().join("home"))
        .env("TMPDIR", fixture.path().join("tmp"))
        .env("HF_HUB_OFFLINE", "1")
        .args(flags)
        .arg("--")
        .arg(query)
        .arg(fixture.path().join("scope"))
        .output()
        .unwrap()
}

#[test]
fn empty_host_protocol_is_successful() {
    let result = search(&["--json", "--metis-protocol", "1"], "cache validation");
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stderr.is_empty());
    let wire: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(wire, serde_json::json!({"protocol": 1, "results": []}));
}

#[test]
fn ordinary_cli_preserves_empty_no_match_status() {
    for flags in [vec![], vec!["--json"]] {
        let result = search(&flags, "cache validation");
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stderr.is_empty());
        if flags.is_empty() {
            assert!(result.stdout.is_empty());
        } else {
            let wire: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(wire, serde_json::json!([]));
        }
    }
}

#[test]
fn runtime_check_reports_missing_prepared_assets_and_rejects_relative_model_paths() {
    for (directory, expected) in [
        (None, "ASSET_MISSING_OR_CORRUPT: prepared bekko128"),
        (Some("absolute"), "ASSET_MISSING_OR_CORRUPT: prepared bekko128"),
        (Some("relative"), "unapproved model or file set"),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let mut models = serde_json::Map::new();
        for (name, revision, files) in [
            (
                "bekko128",
                "1".repeat(40),
                vec!["manifest.json", "tokenizer.json", "bekko128.pack"],
            ),
            (
                "blink-code",
                "2".repeat(40),
                vec![
                    "manifest.json",
                    "tokenizer.json",
                    "config.json",
                    "model.safetensors",
                ],
            ),
        ] {
            let files: serde_json::Map<String, serde_json::Value> = files
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        serde_json::json!({"bytes": 1, "sha256": "0".repeat(64)}),
                    )
                })
                .collect();
            models.insert(
                name.into(),
                serde_json::json!({"revision": revision, "files": files}),
            );
        }
        if let Some(directory) = directory {
            let directory = if directory == "absolute" {
                fixture.path().join("shared-model")
            } else {
                "relative-model".into()
            };
            models.get_mut("bekko128").unwrap()["directory"] =
                directory.to_string_lossy().into_owned().into();
        }
        let catalog = serde_json::json!({"format_version": 2, "models": models});
        fs::write(fixture.path().join("assets.json"), catalog.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_metis_semantic"))
            .env("METIS_SEMANTIC_RUNTIME_DIR", fixture.path())
            .env("HF_HUB_OFFLINE", "1")
            .arg("--check-runtime")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn host_errors_are_not_empty_success() {
    for (flags, query) in [
        (vec!["--json", "--metis-protocol", "1"], "the"),
        (vec!["--json", "--metis-protocol", "2"], "cache validation"),
    ] {
        let result = search(&flags, query);
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        assert!(!result.stderr.is_empty());
    }
}
