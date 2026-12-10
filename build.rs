use std::{
    env,
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn watch_git_path(name: &str) {
    if let Some(path) = git(&["rev-parse", "--git-path", name]) {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn main() {
    for input in [
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "src",
        "web",
        "catalog",
        "integrations",
        "app",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-env-changed=LOOM_UPDATE_SOURCE");
    // Do not identify an exported copy with an unrelated enclosing Git repo.
    let commit = if Path::new(".git").exists() {
        watch_git_path("HEAD");
        if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
            // Watch the ref even if it's currently packed: a subsequent commit
            // may create a loose ref without changing HEAD or packed-refs.
            watch_git_path(&reference);
            if let Some(path) = git(&["rev-parse", "--git-path", "packed-refs"])
                && Path::new(&path).exists()
            {
                println!("cargo:rerun-if-changed={path}");
            }
        }
        git(&["rev-parse", "--verify", "HEAD"]).filter(|sha| {
            matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
        })
    } else {
        None
    };
    let timestamp = env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| (0..=253_402_300_799).contains(n))
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        });
    println!(
        "cargo:rustc-env=LOOM_BUILD_COMMIT={}",
        commit.unwrap_or_default()
    );
    println!("cargo:rustc-env=LOOM_BUILD_EPOCH={timestamp}");
}
