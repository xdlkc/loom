mod admin;
mod build_info;
mod bundled;
mod config;
mod desktop;
mod gateway;
mod harness;
mod install;
mod manage;
mod multipart;
mod network;
mod onboarding;
mod realtime;
mod telemetry;
mod unified;
mod update;
use clap::{Parser, Subcommand};
use config::Result;
use std::{io::IsTerminal, path::PathBuf, sync::Arc};
#[derive(Parser)]
#[command(version = build_info::CLI_VERSION.as_str(), about = "Loom — local-only unified model gateway.")]
struct Cli {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Print package version, Git commit (when available), and UTC build timestamp.
    Version,
    Init,
    /// Fetch, build, install and restart Loom while preserving local configuration.
    Update,
    /// Install this binary and user autostart service, preserving local configuration.
    Install {
        #[arg(
            long,
            help = "Deploy files and generate service configuration without starting it"
        )]
        no_start: bool,
    },
    Serve {
        #[arg(long, default_value_t = 4319)]
        port: u16,
        #[arg(long)]
        admin_port: Option<u16>,
    },
    /// Open the local management console with a one-use browser login ticket.
    Console {
        #[arg(long, default_value_t = 4320)]
        port: u16,
        /// Browser hostname; the launch request always uses the loopback IP.
        #[arg(long, default_value = "loom.localhost", value_parser = ["loom.localhost", "localhost", "127.0.0.1"])]
        host: String,
        #[arg(long, value_parser = ["onboarding", "providers", "integrations", "overview", "requests", "sessions", "settings"])]
        page: Option<String>,
    },
    /// Choose providers and enter hidden API Keys; names, URLs and models are preset.
    #[command(alias = "configure")]
    Add {
        /// Optional provider names, e.g. zenmux deepseek. Omit to choose interactively.
        #[arg(value_delimiter = ',', conflicts_with = "custom")]
        providers: Vec<String>,
        /// Manually configure an unlisted provider.
        #[arg(long)]
        custom: bool,
    },
    SetKey {
        provider: String,
    },
    Sync,
    Status,
    Check,
    /// List configured providers and their gateway models offline.
    Models {
        /// Filter by provider route prefix or configuration ID.
        provider: Option<String>,
        /// Print a machine-readable JSON catalog.
        #[arg(long)]
        json: bool,
    },
    /// Diagnose local setup, client sync, and optionally verify provider connectivity.
    #[command(alias = "test")]
    Doctor {
        #[arg(long)]
        ping: bool,
        provider: Option<String>,
        #[arg(long, default_value_t = 4319)]
        port: u16,
        #[arg(long, default_value_t = 4320)]
        admin_port: u16,
    },
    /// Build or open the native macOS desktop app (Loom.app).
    App {
        #[arg(long)]
        build_only: bool,
        #[arg(long)]
        rebuild: bool,
        #[arg(long)]
        app_dir: Option<PathBuf>,
    },
    /// Show proxy mode; set an HTTP/HTTPS proxy URL, or use 'off' for direct access.
    Proxy {
        url: Option<String>,
    },
}
#[tokio::main]
async fn main() {
    if run().await.is_err() {
        eprintln!(
            "操作失败：请检查本机配置、网络或文件权限（可运行 loom doctor 排查）。未输出凭据。"
        );
        std::process::exit(1);
    }
}
async fn run() -> Result<()> {
    let cli = Cli::parse();
    let d = cli.data_dir.unwrap_or_else(config::data_dir);
    let Some(command) = cli.command else {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            return onboarding::interactive_menu(&d).await;
        }
        return onboarding::print_summary(&d).await;
    };
    match command {
        Command::Version => println!("loom {}", *build_info::CLI_VERSION),
        Command::Proxy { url } => network::proxy(&d, url.as_deref())?,
        Command::Update => update::update(&d)?,
        Command::Console { port, host, page } => {
            admin::open_console(&d, port, &host, page.as_deref()).await?
        }
        Command::Doctor {
            ping,
            provider,
            port,
            admin_port,
        } => {
            manage::run_doctor(
                &d,
                &config::home(),
                port,
                admin_port,
                ping,
                provider.as_deref(),
            )
            .await?
        }
        Command::App {
            build_only,
            rebuild,
            app_dir,
        } => desktop::launch_app(&d, app_dir.as_deref(), build_only, rebuild)?,
        Command::Install { no_start } => {
            if !no_start
                && std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal()
                && onboarding::needs_setup(&d)?
            {
                onboarding::configure(&d, &[], false)?;
            }
            install::install(d, no_start).await?;
        }
        Command::Init => {
            config::init(&d)?;
            println!(
                "已初始化。运行 loom add（或打开 Loom.app / loom console），选择供应商并输入 Key 即可。"
            );
        }
        Command::Add { providers, custom } => onboarding::configure(&d, &providers, custom)?,
        Command::SetKey { provider } => {
            let r = config::read(&d.join("providers.json"))?;
            let p = r["providers"].get(&provider).ok_or("provider missing")?;
            let kp = PathBuf::from(p["keyFile"].as_str().ok_or("keyFile missing")?);
            let key = rpassword::prompt_password("API Key（隐藏输入）: ")?;
            validate_key(&key)?;
            config::validate_bailian_plan_key(p["baseURL"].as_str().unwrap_or_default(), &key)?;
            config::backup(&kp, &d)?;
            config::write(&kp, key.trim().as_bytes())?;
            println!("Key 已保存在本机。");
        }
        Command::Sync => {
            config::sync(&d, &config::home())?;
            println!("已同步 pi / opencode2 和已有 Claude Code 配置。");
        }
        Command::Status => {
            let r = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(3))
                .build()?
                .get("http://127.0.0.1:4319/health")
                .send()
                .await?;
            if !r.status().is_success() {
                return Err("unhealthy".into());
            }
            println!("本机网关运行正常：http://127.0.0.1:4319/v1");
        }
        Command::Check => {
            let r = config::read(&d.join("providers.json"))?;
            let models = config::catalog(&r)?;
            for m in &models {
                if !std::path::Path::new(m.p["keyFile"].as_str().unwrap()).is_file() {
                    return Err("key missing".into());
                }
            }
            println!("配置有效，{} 个模型；不输出 Key。", models.len());
        }
        Command::Models { provider, json } => manage::list_models(&d, provider.as_deref(), json)?,
        Command::Serve { port, admin_port } => {
            config::init(&d)?;
            let bind = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
            let sync_dir = d.clone();
            tokio::spawn(async move {
                let mut last = vec![];
                loop {
                    if let Ok(raw) = tokio::fs::read(sync_dir.join("providers.json")).await
                        && raw != last
                        && config::sync_for_port(&sync_dir, &config::home(), port).is_ok()
                    {
                        last = raw;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            });
            println!("本机模型网关：http://127.0.0.1:{port}/v1");
            let telemetry = telemetry::Store::open(&d)?;
            let admin_bind = tokio::net::TcpListener::bind((
                std::net::Ipv4Addr::LOCALHOST,
                admin_port.unwrap_or(port.checked_add(1).unwrap_or(0)),
            ))
            .await?;
            let admin_port = admin_bind.local_addr()?.port();
            println!("本机管控台：http://127.0.0.1:{admin_port}/；运行 loom console 安全登录。");
            let admin_app = admin::App::new(d.clone(), telemetry.clone(), admin_port, port);
            tokio::spawn(async move {
                let _ = axum::serve(admin_bind, admin::router(admin_app)).await;
            });
            let imports = telemetry.clone();
            let import_dir = d.clone();
            let import_home = config::home();
            tokio::spawn(async move {
                loop {
                    let store = imports.clone();
                    let data = import_dir.clone();
                    let home = import_home.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if store.setting("import_sessions", serde_json::json!(true)) == true {
                            let _ = harness::import(&store, &home, &data);
                        }
                        let _ = store.retention();
                    })
                    .await;
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                }
            });
            axum::serve(
                bind,
                gateway::router(gateway::App {
                    telemetry: Some(telemetry),
                    #[cfg(test)]
                    upstream_override: None,
                    dir: d,
                    port,
                    permits: Arc::new(tokio::sync::Semaphore::new(8)),
                }),
            )
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await?;
        }
    }
    Ok(())
}
fn validate_key(s: &str) -> Result<()> {
    if s.trim().is_empty()
        || !s.trim().bytes().all(|b| b.is_ascii_graphic())
        || s.contains(['"', '\\'])
    {
        return Err("invalid key".into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn safe_urls() {
        for s in ["http://a", "https://user:pass@a", "https://a/?key=x"] {
            assert!(config::endpoint(s).is_err());
        }
    }
    #[test]
    fn native_routes() {
        for (base, native) in [
            (
                "https://api.deepseek.com",
                "https://api.deepseek.com/anthropic/v1/messages",
            ),
            (
                "https://api.kimi.com/coding/v1",
                "https://api.kimi.com/coding/v1/messages",
            ),
            (
                "https://api.longcat.chat/openai/v1",
                "https://api.longcat.chat/anthropic/v1/messages",
            ),
        ] {
            assert_eq!(
                config::anthropic(&json!({"baseURL":base}))
                    .unwrap()
                    .unwrap(),
                native
            );
        }
    }
    #[test]
    fn longcat_auth_follows_the_resolved_native_host() {
        assert!(config::anthropic_bearer(
            &json!({"baseURL":"https://api.longcat.chat/openai/v1"})
        ));
        assert!(config::anthropic_bearer(
            &json!({"baseURL":"https://custom.invalid/v1","anthropicBaseURL":"https://api.longcat.chat/anthropic"})
        ));
        assert!(!config::anthropic_bearer(
            &json!({"prefix":"longcat","baseURL":"https://api.deepseek.com"})
        ));
    }
    #[test]
    fn config_private_idempotent() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let key = std::fs::read(d.path().join("hub.key")).unwrap();
        config::init(d.path()).unwrap();
        assert_eq!(key, std::fs::read(d.path().join("hub.key")).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(d.path().join("hub.key"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}
