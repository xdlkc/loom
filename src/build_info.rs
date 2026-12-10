use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::sync::LazyLock;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const COMMIT: &str = env!("LOOM_BUILD_COMMIT");

fn commit() -> Option<&'static str> {
    (!COMMIT.is_empty()).then_some(COMMIT)
}

static BUILT_AT: LazyLock<String> = LazyLock::new(|| {
    env!("LOOM_BUILD_EPOCH")
        .parse()
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_secs)
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| "unknown".into())
});

pub static CLI_VERSION: LazyLock<String> = LazyLock::new(|| {
    let revision = commit().map_or("commit unknown", |sha| &sha[..8]);
    format!("{VERSION} ({revision}, built {})", *BUILT_AT)
});

pub fn json() -> Value {
    json!({
        "version": VERSION,
        "commit": commit(),
        "built_at": BUILT_AT.as_str(),
    })
}
