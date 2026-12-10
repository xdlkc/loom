use serde_json::json;
use std::{
    fs,
    process::{Command, Stdio},
};

#[test]
fn bare_loom_command_prints_friendly_summary_when_non_interactive() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("data");
    let r = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["--data-dir", d.to_str().unwrap()])
        .env_clear()
        .env("HOME", t.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let out = String::from_utf8_lossy(&r.stdout);
    assert!(out.contains("Loom 本机统一模型网关"));
    assert!(out.contains("loom doctor --ping"));
    assert!(out.contains("loom models"));
    assert!(out.contains("loom console"));
    let key = fs::read_to_string(d.join("hub.key")).unwrap();
    assert!(!out.contains(key.trim()));
}

#[test]
fn doctor_offline_diagnostics_report_status_without_leaking_secrets() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("data");
    fs::create_dir_all(d.join("keys")).unwrap();
    let kf = d.join("keys/local-deepseek.key");
    fs::write(&kf, "DOCTOR_SECRET_FIXTURE").unwrap();
    fs::write(d.join("hub.key"), "HUB_SECRET_FIXTURE\n").unwrap();
    fs::write(
        d.join("providers.json"),
        serde_json::to_vec(&json!({
            "proxy": "http://127.0.0.1:17890",
            "providers": {
                "local-deepseek": {
                    "prefix": "deepseek",
                    "name": "DeepSeek · API 钱包",
                    "baseURL": "https://api.deepseek.com",
                    "enabled": true,
                    "keyFile": kf,
                    "models": [{"id": "deepseek-flash", "name": "DeepSeek Flash"}]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let r = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args([
            "--data-dir",
            d.to_str().unwrap(),
            "doctor",
            "--port",
            "14399",
            "--admin-port",
            "14400",
        ])
        .env_clear()
        .env("HOME", t.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let out = String::from_utf8_lossy(&r.stdout);
    assert!(out.contains("[1/4]") && out.contains("[4/4]"));
    assert!(out.contains("DeepSeek"));
    assert!(!out.contains("DOCTOR_SECRET_FIXTURE"));
    assert!(!out.contains("HUB_SECRET_FIXTURE"));
    assert!(!out.contains("17890"));
}

#[test]
fn models_lists_the_offline_catalog_without_exposing_credentials() {
    let t = tempfile::tempdir().unwrap();
    let key = t.path().join("SECRET_KEY_PATH");
    fs::write(&key, "UPSTREAM_SECRET_FIXTURE").unwrap();
    let registry_path = t.path().join("providers.json");
    let registry = serde_json::to_vec(&json!({
        "providers": {
            "local-zenmux": {
                "name": "ZenMux", "enabled": true,
                "baseURL": "https://zenmux.ai/api/v1", "keyFile": key,
                "models": [
                    {"id": "local", "contextWindow": 128000, "maxTokens": 8192},
                    {"id": "xiaomi/mimo-v2.6-flash", "enabled": false}
                ]
            },
            "other-account": {
                "prefix": "zenmux", "name": "Other account", "enabled": true,
                "baseURL": "https://example.invalid/v1", "keyFile": t.path().join("missing"),
                "models": [{"id": "custom", "maxTokens": 512}]
            },
            "paused": {
                "prefix": "zenmux", "enabled": false,
                "models": [{"id": "disabled-provider-model"}]
            }
        }
    }))
    .unwrap();
    fs::write(&registry_path, &registry).unwrap();

    let run = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_loom"))
            .arg("--data-dir")
            .arg(t.path())
            .arg("models")
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        assert!(result.stderr.is_empty());
        let out = String::from_utf8(result.stdout).unwrap();
        assert!(!out.contains("SECRET_KEY_PATH"));
        assert!(!out.contains("UPSTREAM_SECRET_FIXTURE"));
        out
    };

    let text = run(&["local-zenmux"]);
    assert!(text.contains("zenmux (ZenMux) · 已启用 · Key 已保存"));
    assert!(text.contains("zenmux/local  ctx 128000  max-out 8192"));
    assert!(text.contains("zenmux/meta/muse-wonder-1.0"));
    assert!(!text.contains("mimo-v2.6-flash"));
    assert!(!text.contains("Other account"));

    let catalog: serde_json::Value = serde_json::from_str(&run(&["zenmux", "--json"])).unwrap();
    let providers = catalog["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 3);
    let provider = |id: &str| providers.iter().find(|p| p["id"] == id).unwrap();
    assert_eq!(provider("local-zenmux")["has_key"], true);
    assert_eq!(provider("other-account")["has_key"], false);
    assert_eq!(
        provider("other-account")["models"],
        json!([{"id": "zenmux/custom", "context_window": null, "max_output_tokens": 512}])
    );
    assert_eq!(provider("paused")["enabled"], false);
    assert_eq!(provider("paused")["models"], json!([]));
    assert_eq!(fs::read(registry_path).unwrap(), registry);
    assert!(!t.path().join("hub.key").exists());
}

#[test]
fn new_cli_subcommands_expose_expected_flags() {
    for (args, expected) in [
        (vec!["console", "--help"], "--page"),
        (vec!["doctor", "--help"], "--ping"),
        (vec!["models", "--help"], "--json"),
        (vec!["app", "--help"], "--build-only"),
    ] {
        let r = Command::new(env!("CARGO_BIN_EXE_loom"))
            .args(&args)
            .output()
            .unwrap();
        assert!(r.status.success());
        assert!(
            String::from_utf8_lossy(&r.stdout).contains(expected),
            "missing {expected} in {:?}",
            args
        );
    }
}

#[test]
fn both_version_commands_report_the_embedded_build() {
    let run = |arg| {
        let result = Command::new(env!("CARGO_BIN_EXE_loom"))
            .arg(arg)
            .output()
            .unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap()
    };
    let version = run("--version");
    assert_eq!(version, run("version"));
    assert!(version.starts_with(concat!("loom ", env!("CARGO_PKG_VERSION"), " (")));
    let stamp = version.split_once(", built ").unwrap().1;
    assert!(chrono::DateTime::parse_from_rfc3339(stamp.trim_end_matches(")\n")).is_ok());
    let hash = env!("LOOM_BUILD_COMMIT");
    assert!(version.contains(if hash.is_empty() {
        "commit unknown"
    } else {
        &hash[..8]
    }));
}
