//! Public model additions shipped with Loom; private provider files stay untouched.
use crate::config::Result;
use serde_json::Value;
use std::sync::LazyLock;

const CATALOGS: [&str; 6] = [
    include_str!("../catalog/zenmux.json"),
    include_str!("../catalog/glm.json"),
    include_str!("../catalog/kimi.json"),
    include_str!("../catalog/minimax.json"),
    include_str!("../catalog/openai.json"),
    include_str!("../catalog/qwen-token.json"),
];

// Parsed once; catalog lookups (including on request routing) do not fetch or parse remote data.
static COMPATIBLE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/compatible.json"))
        .expect("valid embedded compatible catalog")
});

fn compatible(base: &str) -> Option<&'static Value> {
    COMPATIBLE["catalogs"]
        .as_array()
        .expect("embedded catalogs array")
        .iter()
        .find(|e| e["baseURL"].as_str() == Some(base.trim_end_matches('/')))
}

pub fn chat_only(base: &str) -> bool {
    crate::config::is_bailian_token_plan(base)
        || compatible(base).is_some_and(|e| e["chatOnly"] == true)
}

pub fn models_for_base(base: &str) -> Result<Vec<Value>> {
    let normalized = base.trim_end_matches('/');
    let mut out = vec![];
    for raw in CATALOGS {
        let catalog: Value = serde_json::from_str(raw)?;
        if Some(normalized) != catalog["baseURL"].as_str() {
            continue;
        }
        out.extend(
            catalog["models"]
                .as_array()
                .ok_or("bundled models required")?
                .iter()
                .cloned(),
        );
    }
    if let Some(catalog) = compatible(base) {
        for m in catalog["models"]
            .as_array()
            .ok_or("compatible models required")?
        {
            if !out.iter().any(|original| original["id"] == m["id"]) {
                out.push(m.clone());
            }
        }
    }
    Ok(out)
}

pub fn supplement(provider: &Value, models: &mut Vec<Value>) -> Result<()> {
    if provider["includeBundledModels"] == false {
        return Ok(());
    }
    let Some(provider_base) = provider["baseURL"].as_str() else {
        return Ok(());
    };
    for m in models_for_base(provider_base)? {
        // Even a disabled local entry takes precedence over the public catalog.
        if !models.iter().any(|local| local["id"] == m["id"]) {
            models.push(m);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use serde_json::json;

    fn registry() -> Value {
        json!({"providers":{"local-zenmux":{"enabled":true,"baseURL":"https://zenmux.ai/api/v1/",
            "keyFile":"FIXTURE_KEY_FILE","models":[{"id":"anthropic/claude-sonnet-5.5"}]}}})
    }
    #[test]
    fn compatible_catalog_is_offline_and_scoped_to_exact_endpoint() {
        let entries = COMPATIBLE["catalogs"].as_array().unwrap();
        let mut bases = std::collections::HashSet::new();
        for entry in entries {
            let base = entry["baseURL"].as_str().unwrap();
            assert_eq!(config::endpoint(base).unwrap(), base);
            assert!(bases.insert(base));
            let mut ids = std::collections::HashSet::new();
            for model in entry["models"].as_array().unwrap() {
                let id = model["id"].as_str().unwrap();
                assert!(config::valid_model_id(id) && ids.insert(id));
                assert!(model["input"].as_array().unwrap().contains(&json!("text")));
                assert!(model["contextWindow"].as_u64().unwrap() >= 1024);
                assert!(model["maxTokens"].as_u64().unwrap() >= 1);
            }
        }
        let qwen = "https://dashscope.aliyuncs.com/compatible-mode/v1";
        let plan = "https://coding.dashscope.aliyuncs.com/v1";
        assert!(chat_only(qwen));
        assert!(chat_only(&format!("{plan}/")));
        assert!(!chat_only(
            "https://coding.dashscope.aliyuncs.com/different/v1"
        ));
        assert!(
            models_for_base(qwen)
                .unwrap()
                .iter()
                .any(|m| m["id"] == "qwen4-max")
        );
        assert!(
            !models_for_base(plan)
                .unwrap()
                .iter()
                .any(|m| m["id"] == "qwen4-max")
        );
    }

    #[test]
    fn compatible_catalog_reaches_pi_and_opencode_without_exporting_provider_keys() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let registry = json!({"providers":{"local-router":{
            "enabled": true, "prefix":"router",
            "baseURL":"https://openrouter.ai/api/v1/",
            "keyFile":"UPSTREAM_PRIVATE_FIXTURE",
            "models":[{"id":"qwen/qwen4-max","enabled":false}]
        }}});
        config::init(d.path()).unwrap();
        config::save(&d.path().join("providers.json"), &registry).unwrap();
        config::sync(d.path(), &home).unwrap();
        let id = "router/anthropic/claude-opus-5.5";
        let pi = config::read(&home.join(".pi/agent/models.json")).unwrap();
        let oc = config::read(&home.join(".config/opencode/opencode.json")).unwrap();
        assert!(
            pi["providers"]["hub"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == id)
        );
        assert!(oc["providers"]["hub"]["models"].get(id).is_some());
        assert!(
            oc["providers"]["hub"]["models"]
                .get("router/qwen/qwen4-max")
                .is_none()
        );
        for exported in [pi, oc] {
            assert!(!exported.to_string().contains("UPSTREAM_PRIVATE_FIXTURE"));
        }
        assert_eq!(
            config::read(&d.path().join("providers.json")).unwrap(),
            registry
        );
    }

    #[test]
    fn supplements_legacy_registry_without_mutating_it_or_creating_providers() {
        let r = registry();
        let before = r.clone();
        let models = config::catalog(&r).unwrap();
        assert_eq!(r, before);
        assert_eq!(models.len(), 9);
        assert!(models.iter().any(|m| m.id == "zenmux/meta/muse-wonder-1.0"));
        assert!(!models.iter().any(|m| m.id.contains("clef")));
        for m in models {
            assert!(config::anthropic(&m.p).unwrap().is_some());
        }
        assert!(
            config::catalog(&json!({"providers":{}}))
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn local_overrides_and_disabled_stubs_take_precedence() {
        let mut r = registry();
        r["providers"]["local-zenmux"]["models"] = json!([
            {"id":"xiaomi/mimo-v2.6-flash","enabled":false},
            {"id":"meta/muse-wonder-1.0","name":"Custom name","maxTokens":777,"contextWindow":12345},
            {"id":"my-custom-model","maxTokens":444}
        ]);
        let models = config::catalog(&r).unwrap();
        assert!(
            !models
                .iter()
                .any(|m| m.id == "zenmux/xiaomi/mimo-v2.6-flash")
        );
        let custom = models
            .iter()
            .find(|m| m.id == "zenmux/meta/muse-wonder-1.0")
            .unwrap();
        assert_eq!(custom.m["name"], "Custom name");
        assert_eq!(custom.m["maxTokens"], 777);
        assert_eq!(models.iter().filter(|m| m.id == custom.id).count(), 1);
        assert!(models.iter().any(|m| m.id == "zenmux/my-custom-model"));
    }
    #[test]
    fn opt_out_disabled_and_unrelated_routes_do_not_gain_models() {
        let mut r = registry();
        r["providers"]["local-zenmux"]["includeBundledModels"] = json!(false);
        assert_eq!(config::catalog(&r).unwrap().len(), 1);
        r["providers"]["local-zenmux"]["includeBundledModels"] = json!(true);
        r["providers"]["local-zenmux"]["baseURL"] = json!("https://custom.invalid/v1");
        assert_eq!(config::catalog(&r).unwrap().len(), 1);
        r["providers"]["local-zenmux"]["baseURL"] = json!("https://zenmux.ai/api/v1");
        r["providers"]["local-zenmux"]["enabled"] = json!(false);
        assert!(config::catalog(&r).unwrap().is_empty());
    }
    #[test]
    fn new_vision_models_supplement_presets_without_replacing_local_choices() {
        for (provider, id) in [
            ("glm", "glm-5.4"),
            ("kimi", "k3.2-flash"),
            ("minimax", "MiniMax-M4"),
        ] {
            let preset = crate::manage::PRESETS
                .iter()
                .find(|p| p.id == provider)
                .unwrap();
            let mut p = crate::manage::preset_provider(preset, std::path::Path::new("fixture"));
            let first = p["models"][0].clone();
            let mut models = p["models"].as_array().unwrap().clone();
            supplement(&p, &mut models).unwrap();
            assert_eq!(models[0], first);
            let found = models.iter().find(|m| m["id"] == id).unwrap();
            assert_eq!(found["input"], json!(["text", "image"]));
            assert!(found["contextWindow"].as_u64().unwrap() >= 1_000_000);
            assert!(config::find_provider_model(&p, id).unwrap().is_some());

            let disabled = json!({"id":id,"enabled":false,"name":"My choice"});
            p["models"].as_array_mut().unwrap().push(disabled.clone());
            let mut listed = p["models"].as_array().unwrap().clone();
            supplement(&p, &mut listed).unwrap();
            assert_eq!(
                listed.iter().filter(|m| m["id"] == id).collect::<Vec<_>>(),
                vec![&disabled]
            );
            p["includeBundledModels"] = json!(false);
            let mut local = Vec::new();
            supplement(&p, &mut local).unwrap();
            assert!(local.is_empty());
        }
    }
    #[test]
    fn supplements_glm_and_kimi_with_previous_gen_and_lightweight_models() {
        let r = json!({
            "providers": {
                "local-glm-plan": {
                    "enabled": true,
                    "baseURL": "https://open.bigmodel.cn/api/coding/paas/v4",
                    "keyFile": "FIXTURE_GLM_KEY",
                    "models": [
                        {"id": "glm-5.3", "name": "Local GLM 5.3"},
                        {"id": "glm-4.6", "enabled": false}
                    ]
                },
                "local-kimi": {
                    "enabled": true,
                    "baseURL": "https://api.kimi.com/coding/v1",
                    "keyFile": "FIXTURE_KIMI_KEY",
                    "models": [
                        {"id": "k3.1-pro"}
                    ]
                }
            }
        });
        let models = config::catalog(&r).unwrap();
        let glm_models: Vec<_> = models
            .iter()
            .filter(|m| m.id.starts_with("glm/"))
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(glm_models.len(), 11);
        assert!(!glm_models.contains(&"glm/glm-4.6"));
        for expected in [
            "glm/glm-5.4",
            "glm/glm-5.3",
            "glm/glm-5.3-flash",
            "glm/glm-5.2",
            "glm/glm-5.1",
            "glm/glm-5-turbo",
            "glm/glm-5",
            "glm/glm-4.7",
            "glm/glm-4.5",
            "glm/glm-4.5-air",
        ] {
            assert!(glm_models.contains(&expected), "missing {expected}");
        }
        assert_eq!(
            models.iter().find(|m| m.id == "glm/glm-5.3").unwrap().m["name"],
            "Local GLM 5.3"
        );

        let kimi_models: Vec<_> = models
            .iter()
            .filter(|m| m.id.starts_with("kimi/"))
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(kimi_models.len(), 7);
        for expected in [
            "kimi/k3.2-flash",
            "kimi/k3.1-pro",
            "kimi/k3.1-pro-highspeed",
            "kimi/k3",
            "kimi/k3-256k",
            "kimi/kimi-for-coding",
            "kimi/kimi-for-coding-highspeed",
        ] {
            assert!(kimi_models.contains(&expected), "missing {expected}");
        }
    }
    #[test]
    fn supplements_openai_with_local_overrides_and_no_native_anthropic_route() {
        let r = json!({
            "providers": {
                "local-openai": {
                    "enabled": true,
                    "baseURL": "https://api.openai.com/v1",
                    "keyFile": "FIXTURE_OPENAI_KEY",
                    "models": [
                        {"id": "gpt-5.4-mini", "name": "Local GPT-5.4 Mini"},
                        {"id": "gpt-4.1", "enabled": false}
                    ]
                }
            }
        });
        let models = config::catalog(&r).unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids.len(), 11);
        assert!(!ids.contains(&"openai/gpt-4.1"));
        for expected in [
            "openai/gpt-5.4-mini",
            "openai/gpt-5.4-nano",
            "openai/gpt-5.4",
            "openai/gpt-6-luna",
            "openai/gpt-6.2-sol",
            "openai/gpt-6.2-astra",
            "openai/gpt-4.1-mini",
        ] {
            assert!(ids.contains(&expected), "missing {expected}");
        }
        assert_eq!(
            models
                .iter()
                .find(|m| m.id == "openai/gpt-5.4-mini")
                .unwrap()
                .m["name"],
            "Local GPT-5.4 Mini"
        );
        for m in models {
            assert!(config::anthropic(&m.p).unwrap().is_none());
        }
    }
}
