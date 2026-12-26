use rand::RngCore;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .expect("HOME required")
}
pub fn data_dir() -> PathBuf {
    std::env::var_os("MODEL_HUB_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            home().join(if cfg!(target_os = "macos") {
                "Library/Application Support/ModelHub/.local"
            } else {
                ".local/share/ModelHub/.local"
            })
        })
}
pub fn read(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}
pub fn read_or(p: &Path) -> Result<Value> {
    if p.exists() { read(p) } else { Ok(json!({})) }
}
// OpenCode also reads opencode.jsonc. Merging into it is safe only when it is a
// comment-free JSON document: rewriting would otherwise drop user comments, and
// two config files side by side makes the effective one ambiguous.
fn has_comments(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut string = false;
    while i < b.len() {
        match b[i] {
            b'\\' if string => i += 1,
            b'"' => string = !string,
            b'/' if !string && (b.get(i + 1) == Some(&b'/') || b.get(i + 1) == Some(&b'*')) => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}
pub fn opencode_file(h: &Path) -> Result<PathBuf> {
    let json = h.join(".config/opencode/opencode.json");
    let jsonc = h.join(".config/opencode/opencode.jsonc");
    if !jsonc.exists() {
        return Ok(json);
    }
    if json.exists() {
        return Err("opencode.json and opencode.jsonc both exist; not overwritten".into());
    }
    let text = fs::read_to_string(&jsonc)?;
    if has_comments(&text) {
        return Err("opencode.jsonc contains comments; not overwritten".into());
    }
    serde_json::from_str::<Value>(&text)
        .map_err(|_| "opencode.jsonc is not comment-free JSON; not overwritten")?;
    Ok(jsonc)
}
pub fn write(p: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    fs::create_dir_all(p.parent().ok_or("parent required")?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
    }
    let t = p.with_extension(format!("tmp-{:016x}", rand::random::<u64>()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&t)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(t, p)?;
    Ok(())
}
pub fn save(p: &Path, v: &Value) -> Result<()> {
    write(p, &serde_json::to_vec_pretty(v)?)
}
pub fn backup(p: &Path, d: &Path) -> Result<()> {
    if p.exists() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        write(
            &d.join("backups")
                .join(format!("{n}-{}", p.file_name().unwrap().to_string_lossy())),
            &fs::read(p)?,
        )?;
    }
    Ok(())
}
pub fn init(d: &Path) -> Result<()> {
    if !d.join("providers.json").exists() {
        save(
            &d.join("providers.json"),
            &json!({"proxy":"","providers":{}}),
        )?;
    }
    if !d.join("hub.key").exists() {
        let mut b = [0u8; 32];
        rand::rng().fill_bytes(&mut b);
        write(
            &d.join("hub.key"),
            format!(
                "hub-{}\n",
                b.iter().map(|v| format!("{v:02x}")).collect::<String>()
            )
            .as_bytes(),
        )?;
    }
    Ok(())
}
pub fn endpoint(base: &str) -> Result<String> {
    let u = reqwest::Url::parse(base)?;
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err("HTTPS endpoint without credentials required".into());
    }
    Ok(base.trim_end_matches('/').into())
}
pub const BAILIAN_TOKEN_PLAN: &str =
    "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1";
const BAILIAN_TOKEN_ANTHROPIC: &str =
    "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic";
const BAILIAN_TOKEN_HOST: &str = "token-plan.cn-beijing.maas.aliyuncs.com";

pub fn is_bailian_token_plan(base: &str) -> bool {
    base.trim_end_matches('/') == BAILIAN_TOKEN_PLAN
}

// Check the Token Plan key's documented shape only on the Token Plan endpoint.
// Coding Plan keys can also start with sk-sp-; format alone cannot identify the plan.
pub fn validate_bailian_plan_key(base: &str, key: &str) -> Result<()> {
    if reqwest::Url::parse(base).is_ok_and(|u| u.host_str() == Some(BAILIAN_TOKEN_HOST))
        && !key
            .trim()
            .strip_prefix("sk-sp-")
            .is_some_and(|s| !s.is_empty())
    {
        return Err("百炼 Token Plan 需要套餐专属 API Key（sk-sp-）；同前缀不代表同套餐。".into());
    }
    Ok(())
}

pub fn anthropic(p: &Value) -> Result<Option<String>> {
    let base = p["baseURL"].as_str().ok_or("baseURL required")?;
    if is_bailian_token_plan(base) {
        if p["anthropicBaseURL"]
            .as_str()
            .is_some_and(|value| value.trim_end_matches('/') != BAILIAN_TOKEN_ANTHROPIC)
        {
            return Err("百炼 Token Plan 只能使用套餐专属 Anthropic 地址。".into());
        }
        return Ok(Some(format!("{BAILIAN_TOKEN_ANTHROPIC}/v1/messages")));
    }
    let native = p["anthropicBaseURL"]
        .as_str()
        .or(match base.trim_end_matches('/') {
            "https://zenmux.ai/api/v1" => Some("https://zenmux.ai/api/anthropic"),
            "https://open.bigmodel.cn/api/coding/paas/v4" => {
                Some("https://open.bigmodel.cn/api/anthropic")
            }
            "https://api.z.ai/api/coding/paas/v4" => Some("https://api.z.ai/api/anthropic"),
            "https://api.deepseek.com" => Some("https://api.deepseek.com/anthropic"),
            "https://api.kimi.com/coding/v1" => Some("https://api.kimi.com/coding"),
            "https://api.minimax.cn/v1" => Some("https://api.minimax.cn/anthropic"),
            "https://api.minimaxi.com/v1" => Some("https://api.minimaxi.com/anthropic"),
            "https://api.minimax.io/v1" => Some("https://api.minimax.io/anthropic"),
            "https://api.longcat.chat/openai/v1" => Some("https://api.longcat.chat/anthropic"),
            _ => None,
        });
    native
        .map(|v| {
            let b = endpoint(v)?;
            Ok(format!(
                "{b}{}",
                if b.ends_with("/v1") {
                    "/messages"
                } else {
                    "/v1/messages"
                }
            ))
        })
        .transpose()
}
// LongCat and Bailian Token Plan document Bearer authentication for Messages.
// Determine this from the resolved upstream URL, not a user-selected provider prefix.
pub fn anthropic_bearer(p: &Value) -> bool {
    anthropic(p)
        .ok()
        .flatten()
        .and_then(|s| reqwest::Url::parse(&s).ok())
        .is_some_and(|u| matches!(u.host_str(), Some("api.longcat.chat" | BAILIAN_TOKEN_HOST)))
}
#[derive(Clone, Debug)]
pub struct Model {
    pub id: String,
    pub provider_id: String,
    pub p: Value,
    pub m: Value,
}
pub fn provider_prefix<'a>(pid: &'a str, p: &'a Value) -> &'a str {
    let short = pid.strip_prefix("local-").unwrap_or(pid);
    p["prefix"]
        .as_str()
        .unwrap_or_else(|| short.strip_suffix("-plan").unwrap_or(short))
}
pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || "?#".contains(c))
}
pub fn find_provider(r: &Value, prefix: &str) -> Result<Option<(String, Value)>> {
    let providers = r["providers"].as_object().ok_or("providers required")?;
    let mut matched: Option<(String, Value)> = None;
    for (pid, p) in providers {
        if p["enabled"] != true || provider_prefix(pid, p) != prefix {
            continue;
        }
        if matched.is_some() {
            return Err("ambiguous provider prefix".into());
        }
        endpoint(p["baseURL"].as_str().ok_or("baseURL required")?)?;
        if p["keyFile"].as_str().is_none() {
            return Err("keyFile required".into());
        }
        matched = Some((pid.clone(), p.clone()));
    }
    Ok(matched)
}
pub fn model_disabled(p: &Value, upstream_model: &str) -> bool {
    p["models"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|m| m["id"].as_str() == Some(upstream_model) && m["enabled"] == false)
    })
}
pub fn find_provider_model(p: &Value, upstream_model: &str) -> Result<Option<Value>> {
    if model_disabled(p, upstream_model) {
        return Ok(None);
    }
    let mut models = p["models"].as_array().cloned().unwrap_or_default();
    crate::bundled::supplement(p, &mut models)?;
    Ok(models
        .into_iter()
        .find(|m| m["id"].as_str() == Some(upstream_model) && m["enabled"] != false))
}
pub fn catalog(r: &Value) -> Result<Vec<Model>> {
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    for (pid, p) in r["providers"].as_object().ok_or("providers required")? {
        if p["enabled"] != true {
            continue;
        }
        endpoint(p["baseURL"].as_str().ok_or("baseURL required")?)?;
        anthropic(p)?;
        let prefix = provider_prefix(pid, p);
        if prefix.is_empty()
            || !prefix.as_bytes()[0].is_ascii_lowercase()
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("invalid prefix".into());
        }
        if p["keyFile"].as_str().is_none() {
            return Err("keyFile required".into());
        }
        let mut models = p["models"].as_array().ok_or("models required")?.clone();
        crate::bundled::supplement(p, &mut models)?;
        for m in &models {
            if m["enabled"] == false {
                continue;
            }
            let mid = m["id"].as_str().ok_or("model id required")?;
            if mid.is_empty() || mid.chars().any(|c| c.is_whitespace() || "?#".contains(c)) {
                return Err("invalid model id".into());
            }
            let id = format!("{prefix}/{mid}");
            if !seen.insert(id.clone()) {
                return Err("duplicate model".into());
            }
            out.push(Model {
                id,
                provider_id: pid.clone(),
                p: p.clone(),
                m: m.clone(),
            });
        }
    }
    Ok(out)
}
fn quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}
// Clients only see loopback, so their URL-based vendor detection cannot work.
// Use the actual upstream host, never a user-chosen route prefix or model name.
pub fn direct_openai(p: &Value) -> bool {
    p["baseURL"]
        .as_str()
        .and_then(|s| reqwest::Url::parse(s).ok())
        .is_some_and(|u| u.host_str() == Some("api.openai.com"))
}
pub fn uses_max_completion_tokens(p: &Value, m: &Value) -> bool {
    if let Some(field) = m["compat"]["maxTokensField"].as_str() {
        return field == "max_completion_tokens";
    }
    if let Some(field) = p["piCompat"]["maxTokensField"].as_str() {
        return field == "max_completion_tokens";
    }
    direct_openai(p)
}
fn direct_deepseek(m: &Model) -> bool {
    m.m["reasoning"] == true
        && m.p["baseURL"]
            .as_str()
            .and_then(|s| reqwest::Url::parse(s).ok())
            .is_some_and(|u| u.host_str() == Some("api.deepseek.com"))
}
fn pi_model(m: &Model, label: String) -> Value {
    let mut v = m.m.clone();
    v["id"] = json!(m.id);
    v["name"] = json!(label);
    let mut compat = json!({"supportsStore":false,"supportsDeveloperRole":false,"supportsStrictMode":false,"maxTokensField":"max_tokens","requiresReasoningContentOnAssistantMessages":true});
    if direct_openai(&m.p) {
        compat["maxTokensField"] = json!("max_completion_tokens");
        compat["supportsDeveloperRole"] = json!(true);
        compat["requiresReasoningContentOnAssistantMessages"] = json!(false);
        if m.m["reasoning"] == true {
            compat["supportsReasoningEffort"] = json!(true);
            let mut levels = json!({"minimal":"low","low":"low","medium":"medium","high":"high","xhigh":"high","max":"high"});
            if let Some(custom) = m.m["thinkingLevelMap"].as_object() {
                levels.as_object_mut().unwrap().extend(custom.clone());
            }
            v["thinkingLevelMap"] = levels;
        }
    }
    if direct_deepseek(m) {
        compat["thinkingFormat"] = json!("deepseek");
        compat["supportsReasoningEffort"] = json!(true);
        // Match DeepSeek's documented effort mapping without changing user defaults.
        let mut levels = json!({"minimal":"low","low":"low","medium":"high","high":"high","xhigh":"high","max":"max"});
        if let Some(custom) = m.m["thinkingLevelMap"].as_object() {
            levels.as_object_mut().unwrap().extend(custom.clone());
        }
        v["thinkingLevelMap"] = levels;
    }
    for overrides in [&m.p["piCompat"], &m.m["compat"]] {
        if let Some(extra) = overrides.as_object() {
            compat.as_object_mut().unwrap().extend(extra.clone());
        }
    }
    v["compat"] = compat;
    v
}
fn opencode_model(m: &Model, label: String) -> Value {
    let mut v = json!({"name":label,"capabilities":{"tools":true,"reasoning":{"supported":m.m["reasoning"] == true},"input":m.m.get("input").cloned().unwrap_or(json!(["text"])),"output":["text"]},"limit":{"context":m.m["contextWindow"].as_u64().unwrap_or(128000),"output":m.m["maxTokens"].as_u64().unwrap_or(8192)}});
    if direct_deepseek(m) {
        v["capabilities"]["reasoning"] =
            json!({"supported":true,"toggle":true,"effort":["low","high","max"]});
        v["compatibility"] = json!({"reasoningField":"reasoning_content","requireReasoning":true});
        // The shared OpenAI-compatible package cannot infer DeepSeek's toggle.
        // Explicit body overlays also avoid sending an effort alongside disabled.
        let mut variants = vec![json!({"id":"none","body":{"thinking":{"type":"disabled"}}})];
        for effort in ["low", "high", "max"] {
            variants.push(json!({"id":effort,"body":{"thinking":{"type":"enabled"},"reasoning_effort":effort}}));
        }
        v["variants"] = json!(variants);
    }
    v
}
pub fn sync(d: &Path, h: &Path) -> Result<()> {
    sync_for_port(d, h, 4319)
}
pub fn sync_for_port(d: &Path, h: &Path, port: u16) -> Result<()> {
    let models = catalog(&read(&d.join("providers.json"))?)?;
    if models.is_empty() {
        return Err("add a provider first".into());
    }
    let fallback = models
        .iter()
        .find(|x| x.id == "glm/glm-5.3")
        .unwrap_or(&models[0])
        .id
        .clone();
    let key = d.join("hub.key");
    let pp = h.join(".pi/agent/models.json");
    let sp = h.join(".pi/agent/settings.json");
    let op = opencode_file(h)?;
    let mut pi = read_or(&pp)?;
    let mut settings = read_or(&sp)?;
    let mut oc = read_or(&op)?;
    let label = |m: &Model| {
        let raw = m.m["name"].as_str().unwrap_or(m.m["id"].as_str().unwrap());
        let name = raw
            .split_once(": ")
            .map(|(_, v)| v)
            .unwrap_or(raw)
            .trim_start_matches("Claude ")
            .trim_start_matches("claude-")
            .replace("glm-", "GLM ")
            .replace("DeepSeek-", "DeepSeek ")
            .replace('-', " ");
        format!("hub/{name} · {}", m.id.split('/').next().unwrap())
    };
    pi["providers"]["hub"] = json!({"name":"hub","baseUrl":format!("http://127.0.0.1:{port}/v1"),"api":"openai-completions","apiKey":format!("!cat {}",quote(&key)),"authHeader":true,"models":models.iter().map(|m| pi_model(m,label(m))).collect::<Vec<_>>()});
    let entries: serde_json::Map<String, Value> = models
        .iter()
        .map(|m| (m.id.clone(), opencode_model(m, label(m))))
        .collect();
    oc["providers"]["hub"] = json!({"name":"hub","package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":format!("http://127.0.0.1:{port}/v1"),"apiKey":format!("{{file:{}}}",key.display())},"models":entries});
    if let Some(enabled) = settings["enabledModels"].as_array() {
        let mut list: Vec<Value> = enabled
            .iter()
            .filter(|x| !x.as_str().is_some_and(|s| s.starts_with("hub/")))
            .cloned()
            .collect();
        list.extend(models.iter().map(|m| json!(format!("hub/{}", m.id))));
        settings["enabledModels"] = json!(list);
    }
    if settings["defaultProvider"].is_null() || settings["defaultProvider"] == "hub" {
        settings["defaultProvider"] = json!("hub");
        if !models
            .iter()
            .any(|m| Some(m.id.as_str()) == settings["defaultModel"].as_str())
        {
            settings["defaultModel"] = json!(fallback);
        }
    }
    if oc["model"].is_null()
        || oc["model"].as_str().is_some_and(|v| {
            v.starts_with("hub/") && !models.iter().any(|m| format!("hub/{}", m.id) == v)
        })
    {
        oc["model"] = json!(format!("hub/{fallback}"));
    }
    let pi_extension = h.join(".pi/agent/extensions/loom-observability.ts");
    let oc_plugin = h.join(".config/opencode/plugins/loom-observability");
    for (file, source) in [
        (&pi_extension, include_str!("../integrations/pi.ts")),
        (
            &oc_plugin.join("index.ts"),
            include_str!("../integrations/opencode2.ts"),
        ),
    ] {
        if std::fs::read_to_string(file).ok().as_deref() != Some(source) {
            backup(file, d)?;
            write(file, source.as_bytes())?;
        }
    }
    let mut plugins = oc["plugins"].as_array().cloned().unwrap_or_default();
    if !plugins
        .iter()
        .any(|p| p.as_str() == oc_plugin.to_str() || p["package"].as_str() == oc_plugin.to_str())
    {
        plugins.push(json!({"package":oc_plugin,"options":{}}));
    }
    oc["plugins"] = json!(plugins);
    for (p, v) in [(&pp, &pi), (&sp, &settings), (&op, &oc)] {
        if read_or(p)? != *v {
            backup(p, d)?;
            save(p, v)?;
        }
    }
    let cp = h.join(".claude/settings.json");
    if cp.exists() {
        let mut c = read(&cp)?;
        c["apiKeyHelper"] = json!(format!("cat {}", quote(&key)));
        c["env"]["ANTHROPIC_BASE_URL"] = json!(format!("http://127.0.0.1:{port}"));
        c["env"]["ANTHROPIC_API_KEY"] = json!("");
        c["env"]["ANTHROPIC_AUTH_TOKEN"] = json!("");
        let native: Vec<_> = models
            .iter()
            .filter(|m| anthropic(&m.p).ok().flatten().is_some())
            .collect();
        if !native.is_empty() {
            let mut options = c["modelPicker"]["options"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let prefixes: Vec<_> = models
                .iter()
                .map(|m| m.id.split('/').next().unwrap())
                .collect();
            let old = options.clone();
            options.retain(|o| {
                !o["model"]
                    .as_str()
                    .is_some_and(|id| prefixes.iter().any(|p| id.starts_with(&format!("{p}/"))))
            });
            for m in &native {
                let mut o = old
                    .iter()
                    .find(|o| o["model"] == m.id)
                    .cloned()
                    .unwrap_or(json!({}));
                o["model"] = json!(m.id);
                if o["label"].is_null() {
                    o["label"] = json!(label(m));
                }
                o["description"] = json!(format!(
                    "{}/{}",
                    m.id.split('/').next().unwrap(),
                    m.id.split('/').next_back().unwrap()
                ));
                options.push(o);
            }
            c["modelPicker"]["options"] = json!(options);
            c["modelPicker"]["replaceBuiltInOptions"] = json!(true);
            if c["model"].is_null() {
                c["model"] = json!(native[0].id);
            }
        }
        if read(&cp)? != c {
            backup(&cp, d)?;
            save(&cp, &c)?;
        }
    }
    Ok(())
}
pub fn prompt(s: &str) -> Result<String> {
    use std::io::Write;
    print!("{s}: ");
    io::stdout().flush()?;
    let mut v = String::new();
    io::stdin().read_line(&mut v)?;
    Ok(v.trim().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sync_preserves_oauth_preferences_and_never_exports_upstream_keys() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("data");
        let h = t.path().join("home");
        init(&d).unwrap();
        let kp = d.join("keys/test.key");
        write(&kp, b"UPSTREAM_FIXTURE").unwrap();
        save(&d.join("providers.json"),&json!({"proxy":"","providers":{"local-test":{"prefix":"test","name":"Test","enabled":true,"baseURL":"https://api.deepseek.com","keyFile":kp,"models":[{"id":"deepseek-flash","name":"Flash"}]}}})).unwrap();
        save(
            &h.join(".pi/agent/models.json"),
            &json!({"providers":{"oauth":{"name":"original"}}}),
        )
        .unwrap();
        save(
            &h.join(".claude/settings.json"),
            &json!({"theme":"dark","permissions":{"defaultMode":"manual"}}),
        )
        .unwrap();
        sync(&d, &h).unwrap();
        let pi = read(&h.join(".pi/agent/models.json")).unwrap();
        assert_eq!(pi["providers"]["oauth"]["name"], "original");
        let c = read(&h.join(".claude/settings.json")).unwrap();
        assert_eq!(c["theme"], "dark");
        assert_eq!(c["permissions"]["defaultMode"], "manual");
        assert!(
            !serde_json::to_string(&c)
                .unwrap()
                .contains("UPSTREAM_FIXTURE")
        );
        assert!(c["apiKeyHelper"].as_str().unwrap().contains("hub.key"));
        let before = fs::read(h.join(".claude/settings.json")).unwrap();
        sync(&d, &h).unwrap();
        assert_eq!(before, fs::read(h.join(".claude/settings.json")).unwrap());
    }
    #[test]
    fn registry_rejects_duplicate_or_insecure_routes() {
        let mut r = json!({"providers":{"local-test":{"enabled":true,"baseURL":"http://unsafe.invalid","keyFile":"fixture","models":[{"id":"x"}]}}});
        assert!(catalog(&r).is_err());
        r["providers"]["local-test"]["baseURL"] = json!("https://safe.invalid");
        r["providers"]["local-test"]["models"] = json!([{"id":"x"},{"id":"x"}]);
        assert!(catalog(&r).is_err());
    }
    #[test]
    fn thinking_metadata_follows_upstream_and_preserves_preferences() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("data");
        let h = t.path().join("home");
        init(&d).unwrap();
        let registry = json!({"providers":{
            "custom-route":{"prefix":"wallet","enabled":true,"baseURL":"https://api.deepseek.com/v1","keyFile":"fixture","models":[{"id":"deepseek-flash","reasoning":true},{"id":"deepseek-v4-pro","reasoning":true}]},
            "not-deepseek":{"prefix":"deepseek","enabled":true,"baseURL":"https://other.invalid","keyFile":"fixture","models":[{"id":"deepseek-flash","reasoning":true},{"id":"plain","reasoning":false}]}
        }});
        save(&d.join("providers.json"), &registry).unwrap();
        let preferences = json!({"defaultProvider":"native","defaultModel":"keep","defaultThinkingLevel":"off","modelThinkingLevels":{"hub/wallet/deepseek-flash":"high"},"theme":"dark"});
        save(&h.join(".pi/agent/settings.json"), &preferences).unwrap();
        sync(&d, &h).unwrap();
        assert_eq!(read(&d.join("providers.json")).unwrap(), registry);
        assert_eq!(
            read(&h.join(".pi/agent/settings.json")).unwrap(),
            preferences
        );
        let pi = read(&h.join(".pi/agent/models.json")).unwrap();
        let oc = read(&h.join(".config/opencode/opencode.json")).unwrap();
        for id in ["wallet/deepseek-flash", "wallet/deepseek-v4-pro"] {
            let m = pi["providers"]["hub"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == id)
                .unwrap();
            assert_eq!(m["compat"]["thinkingFormat"], "deepseek");
            assert_eq!(m["compat"]["supportsReasoningEffort"], true);
            assert_eq!(m["thinkingLevelMap"]["medium"], "high");
            assert_eq!(m["thinkingLevelMap"]["max"], "max");
            let m = &oc["providers"]["hub"]["models"][id];
            assert_eq!(m["capabilities"]["reasoning"]["supported"], true);
            assert_eq!(m["compatibility"]["reasoningField"], "reasoning_content");
            let off = &m["variants"][0];
            assert_eq!(off["id"], "none");
            assert_eq!(off["body"]["thinking"]["type"], "disabled");
            assert!(off["body"].get("reasoning_effort").is_none());
        }
        let other = pi["providers"]["hub"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "deepseek/deepseek-flash")
            .unwrap();
        assert!(other["compat"].get("thinkingFormat").is_none());
        assert!(
            oc["providers"]["hub"]["models"]["deepseek/deepseek-flash"]
                .get("variants")
                .is_none()
        );
        assert_eq!(
            oc["providers"]["hub"]["models"]["deepseek/plain"]["capabilities"]["reasoning"]["supported"],
            false
        );
        let before = fs::read(h.join(".pi/agent/models.json")).unwrap();
        sync(&d, &h).unwrap();
        assert_eq!(fs::read(h.join(".pi/agent/models.json")).unwrap(), before);
    }
    #[test]
    fn explicit_pi_compat_and_level_overrides_survive_sync() {
        let m = Model {
            id: "custom/deepseek-flash".into(),
            provider_id: "custom".into(),
            p: json!({"baseURL":"https://api.deepseek.com","piCompat":{"supportsUsageInStreaming":false,"thinkingFormat":"zai"}}),
            m: json!({"id":"deepseek-flash","reasoning":true,"compat":{"thinkingFormat":"deepseek","supportsReasoningEffort":false},"thinkingLevelMap":{"off":null,"medium":"max"}}),
        };
        let pi = pi_model(&m, "fixture".into());
        assert_eq!(pi["compat"]["thinkingFormat"], "deepseek");
        assert_eq!(pi["compat"]["supportsUsageInStreaming"], false);
        assert_eq!(pi["compat"]["supportsReasoningEffort"], false);
        assert_eq!(pi["thinkingLevelMap"]["medium"], "max");
        assert_eq!(pi["thinkingLevelMap"]["off"], Value::Null);
    }
    fn jsonc_fixture(workspace: &Path) -> (PathBuf, PathBuf) {
        let d = workspace.join("data");
        let h = workspace.join("home");
        init(&d).unwrap();
        save(&d.join("providers.json"), &json!({"proxy":"","providers":{"local-test":{"prefix":"test","name":"Test","enabled":true,"baseURL":"https://api.deepseek.com","keyFile":"fixture","models":[{"id":"deepseek-flash","name":"Flash"}]}}})).unwrap();
        (d, h)
    }
    #[test]
    fn sync_merges_comment_free_jsonc_in_place_and_keeps_preferences() {
        let t = tempfile::tempdir().unwrap();
        let (d, h) = jsonc_fixture(t.path());
        let oc = h.join(".config/opencode/opencode.jsonc");
        write(
            &oc,
            br#"{"model":"native/keep","plugins":[{"package":"existing"}],"theme":"dark","providers":{"native":{"name":"native"}}}"#,
        )
        .unwrap();
        sync(&d, &h).unwrap();
        assert!(!h.join(".config/opencode/opencode.json").exists());
        let v = read(&oc).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["model"], "native/keep");
        assert_eq!(v["providers"]["native"]["name"], "native");
        assert!(
            v["providers"]["hub"]["models"]
                .get("test/deepseek-flash")
                .is_some()
        );
        let plugins = v["plugins"].as_array().unwrap();
        assert!(plugins.iter().any(|p| p["package"] == "existing"));
        assert!(plugins.iter().any(|p| {
            p["package"]
                .as_str()
                .is_some_and(|s| s.contains("loom-observability"))
        }));
        // A second sync must stay stable and keep the JSONC file valid JSON.
        let before = fs::read(&oc).unwrap();
        sync(&d, &h).unwrap();
        assert_eq!(before, fs::read(&oc).unwrap());
        assert!(read(&oc).is_ok());
    }
    #[test]
    fn sync_refuses_jsonc_with_comments_or_ambiguous_dual_configs() {
        let t = tempfile::tempdir().unwrap();
        let (d, h) = jsonc_fixture(t.path());
        let oc = h.join(".config/opencode/opencode.jsonc");
        let original = b"{\n  // keep this note\n  \"theme\": \"dark\"\n}\n".to_vec();
        write(&oc, &original).unwrap();
        assert!(sync(&d, &h).is_err());
        assert_eq!(fs::read(&oc).unwrap(), original);
        assert!(!h.join(".config/opencode/opencode.json").exists());
        write(
            &oc,
            br#"{"theme":"dark","url":"https://example.invalid/a//b"}"#,
        )
        .unwrap();
        assert!(sync(&d, &h).is_ok());
        write(&oc, br#"{"theme":"dark"}"#).unwrap();
        write(&h.join(".config/opencode/opencode.json"), b"{}").unwrap();
        assert!(sync(&d, &h).is_err());
    }
    #[test]
    fn bailian_plan_check_is_scoped_to_the_token_plan_endpoint() {
        // The Token Plan endpoint only accepts the documented sk-sp- shape.
        assert!(validate_bailian_plan_key(BAILIAN_TOKEN_PLAN, "sk-sp-FIXTURE").is_ok());
        assert!(validate_bailian_plan_key(BAILIAN_TOKEN_PLAN, "sk-ORDINARY_FIXTURE").is_err());
        assert!(validate_bailian_plan_key(BAILIAN_TOKEN_PLAN, "sk-sp-").is_err());
        assert!(validate_bailian_plan_key(BAILIAN_TOKEN_PLAN, "").is_err());

        // Both plans issue sk-sp- keys, so Coding Plan and metered bases stay unchecked.
        for base in [
            "https://coding.dashscope.aliyuncs.com/v1",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "https://proxy.invalid/v1",
            "not a url",
        ] {
            assert!(validate_bailian_plan_key(base, "sk-sp-FIXTURE").is_ok());
            assert!(validate_bailian_plan_key(base, "sk-ORDINARY_FIXTURE").is_ok());
        }
    }

    #[test]
    fn comment_detection_ignores_strings() {
        assert!(!has_comments(
            r#"{"a":"// not a comment","b":"/* nor this */"}"#
        ));
        assert!(!has_comments(r#"{"a":"escaped \" quote"}"#));
        assert!(has_comments("{\n// line\n}"));
        assert!(has_comments("{/* block */}"));
    }
    #[test]
    fn openai_host_detection_compat_overrides_and_client_sync() {
        assert!(direct_openai(
            &json!({"baseURL":"https://api.openai.com/v1"})
        ));
        assert!(!direct_openai(
            &json!({"prefix":"openai","baseURL":"https://proxy.invalid/v1"})
        ));

        let reasoning_m = Model {
            id: "openai/gpt-5.4-mini".into(),
            provider_id: "local-openai".into(),
            p: json!({"baseURL":"https://api.openai.com/v1"}),
            m: json!({"id":"gpt-5.4-mini","reasoning":true}),
        };
        let pi_reasoning = pi_model(&reasoning_m, "hub/GPT 5.4 Mini · openai".into());
        assert_eq!(
            pi_reasoning["compat"]["maxTokensField"],
            "max_completion_tokens"
        );
        assert_eq!(pi_reasoning["compat"]["supportsDeveloperRole"], true);
        assert_eq!(
            pi_reasoning["compat"]["requiresReasoningContentOnAssistantMessages"],
            false
        );
        assert_eq!(pi_reasoning["compat"]["supportsReasoningEffort"], true);
        assert_eq!(pi_reasoning["thinkingLevelMap"]["minimal"], "low");
        assert_eq!(pi_reasoning["thinkingLevelMap"]["medium"], "medium");
        assert_eq!(pi_reasoning["thinkingLevelMap"]["max"], "high");

        let plain_m = Model {
            id: "openai/gpt-4.1-mini".into(),
            provider_id: "local-openai".into(),
            p: json!({"baseURL":"https://api.openai.com/v1"}),
            m: json!({"id":"gpt-4.1-mini","reasoning":false}),
        };
        let pi_plain = pi_model(&plain_m, "hub/GPT 4.1 Mini · openai".into());
        assert_eq!(
            pi_plain["compat"]["maxTokensField"],
            "max_completion_tokens"
        );
        assert_eq!(pi_plain["compat"]["supportsDeveloperRole"], true);
        assert_eq!(
            pi_plain["compat"]["requiresReasoningContentOnAssistantMessages"],
            false
        );
        assert!(pi_plain["compat"].get("supportsReasoningEffort").is_none());
        assert!(pi_plain.get("thinkingLevelMap").is_none());

        // Explicit piCompat / compat overrides still win.
        let override_m = Model {
            id: "openai/custom".into(),
            provider_id: "local-openai".into(),
            p: json!({"baseURL":"https://api.openai.com/v1","piCompat":{"maxTokensField":"max_tokens","supportsDeveloperRole":false}}),
            m: json!({"id":"custom","reasoning":true,"compat":{"maxTokensField":"max_completion_tokens"}}),
        };
        let pi_override = pi_model(&override_m, "fixture".into());
        assert_eq!(
            pi_override["compat"]["maxTokensField"],
            "max_completion_tokens"
        );
        assert_eq!(pi_override["compat"]["supportsDeveloperRole"], false);
        assert!(uses_max_completion_tokens(&override_m.p, &override_m.m));
        assert!(!uses_max_completion_tokens(
            &json!({"baseURL":"https://api.openai.com/v1","piCompat":{"maxTokensField":"max_tokens"}}),
            &json!({"id":"legacy"})
        ));

        // Sync includes OpenAI in pi/opencode2 while excluding it from Anthropic-only Claude Code picker.
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("data");
        let h = t.path().join("home");
        init(&d).unwrap();
        let kp = d.join("keys/openai.key");
        write(&kp, b"OPENAI_FIXTURE").unwrap();
        let ds_kp = d.join("keys/ds.key");
        write(&ds_kp, b"DS_FIXTURE").unwrap();
        save(
            &d.join("providers.json"),
            &json!({
                "proxy": "",
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "name": "OpenAI · 官方 API",
                        "baseURL": "https://api.openai.com/v1",
                        "enabled": true,
                        "keyFile": kp,
                        "models": [{"id": "gpt-5.4-mini", "name": "GPT-5.4 Mini", "reasoning": true}]
                    },
                    "local-deepseek": {
                        "prefix": "deepseek",
                        "name": "DeepSeek",
                        "baseURL": "https://api.deepseek.com",
                        "enabled": true,
                        "keyFile": ds_kp,
                        "models": [{"id": "deepseek-flash", "name": "DeepSeek Flash", "reasoning": true}]
                    }
                }
            }),
        )
        .unwrap();
        save(&h.join(".claude/settings.json"), &json!({"theme": "dark"})).unwrap();
        sync(&d, &h).unwrap();

        let pi = read(&h.join(".pi/agent/models.json")).unwrap();
        let oc = read(&h.join(".config/opencode/opencode.json")).unwrap();
        let cc = read(&h.join(".claude/settings.json")).unwrap();
        assert!(
            pi["providers"]["hub"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "openai/gpt-5.4-mini")
        );
        assert!(
            oc["providers"]["hub"]["models"]
                .get("openai/gpt-5.4-mini")
                .is_some()
        );
        let cc_options = cc["modelPicker"]["options"].as_array().unwrap();
        assert!(
            cc_options
                .iter()
                .any(|o| o["model"] == "deepseek/deepseek-flash")
        );
        assert!(!cc_options.iter().any(|o| {
            o["model"]
                .as_str()
                .is_some_and(|s| s.starts_with("openai/"))
        }));
    }
    #[test]
    fn provider_and_model_lookup_helpers_respect_enabled_and_ambiguous_prefixes() {
        let r = json!({
            "providers": {
                "local-openai": {
                    "prefix": "openai",
                    "enabled": true,
                    "baseURL": "https://api.openai.com/v1",
                    "keyFile": "openai.key",
                    "models": [
                        {"id": "gpt-5.4-mini", "maxTokens": 128000},
                        {"id": "gpt-4.1", "enabled": false}
                    ]
                },
                "disabled-provider": {
                    "prefix": "off",
                    "enabled": false,
                    "baseURL": "https://example.invalid/v1",
                    "keyFile": "off.key",
                    "models": []
                },
                "dup-a": {
                    "prefix": "dup",
                    "enabled": true,
                    "baseURL": "https://a.invalid/v1",
                    "keyFile": "a.key",
                    "models": []
                },
                "dup-b": {
                    "prefix": "dup",
                    "enabled": true,
                    "baseURL": "https://b.invalid/v1",
                    "keyFile": "b.key",
                    "models": []
                }
            }
        });
        let (pid, p) = find_provider(&r, "openai").unwrap().unwrap();
        assert_eq!(pid, "local-openai");
        assert!(find_provider(&r, "off").unwrap().is_none());
        assert!(find_provider(&r, "missing").unwrap().is_none());
        assert!(find_provider(&r, "dup").is_err());

        assert!(model_disabled(&p, "gpt-4.1"));
        assert!(!model_disabled(&p, "gpt-5.4-mini"));
        assert!(!model_disabled(&p, "text-embedding-3-small"));

        assert_eq!(
            find_provider_model(&p, "gpt-5.4-mini").unwrap().unwrap()["maxTokens"],
            128000
        );
        assert!(find_provider_model(&p, "gpt-6.2-sol").unwrap().is_some());
        assert!(find_provider_model(&p, "gpt-4.1").unwrap().is_none());
        assert!(
            find_provider_model(&p, "text-embedding-3-small")
                .unwrap()
                .is_none()
        );

        assert!(valid_model_id("gpt-image-2"));
        assert!(!valid_model_id(""));
        assert!(!valid_model_id("bad model"));
        assert!(!valid_model_id("bad?model"));
        assert!(!valid_model_id("bad#model"));
    }
}
