// EvoMoss — the self-evolving AI agent
// CLI entry point + first-run onboarding + server launch

mod agent;
mod config;
mod llm;
mod memory;
mod remind;
mod server;
mod store;
mod tools;
mod types;

use clap::{Parser, Subcommand};
use types::AppConfig;

#[derive(Parser)]
#[command(name = "evomoss")]
#[command(about = "🌿 会进化的 AI 助手")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// One-shot message (non-interactive mode)
    message: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动 Web 界面
    Server {
        /// 端口号
        #[arg(short, long, default_value = "7070")]
        port: u16,
    },

    /// 查看已学会的技能
    Skills,

    /// 查看定时提醒
    Reminders,

    /// 查看/修改配置
    Config {
        /// 配置项
        key: Option<String>,
        /// 新值
        value: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    // Init logging (quiet by default)
    tracing_subscriber::fmt()
        .with_env_filter("evomoss=warn")
        .init();

    let cli = Cli::parse();

    // Load or create config
    let cfg = if config::is_first_run() {
        match config::onboarding() {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("配置失败: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        match config::load() {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("配置错误: {}（尝试删除 ~/.evomoss/config.toml 重新配置）", e);
                std::process::exit(1);
            }
        }
    };

    // Check API key
    if cfg.model.api_key.is_empty() {
        eprintln!("API 密钥为空。删除 ~/.evomoss/config.toml 重新配置。");
        std::process::exit(1);
    }

    match cli.command {
        // ── Server mode ─────────────────────────────────
        Some(Commands::Server { port }) => {
            let agent = init_agent(&cfg).await;
            println!();
            println!("  🌿 EvoMoss Server");
            println!();

            if let Err(e) = server::run_server(agent, port).await {
                eprintln!("服务错误: {}", e);
            }
        }

        // ── Skills ──────────────────────────────────────
        Some(Commands::Skills) => {
            let agent = init_agent(&cfg).await;
            println!("{}", agent.format_skills());
        }

        // ── Reminders ───────────────────────────────────
        Some(Commands::Reminders) => {
            let store = remind::ReminderStore::new(config::crons_dir());
            println!("{}", store.format_list());
        }

        // ── Config ──────────────────────────────────────
        Some(Commands::Config { key, value }) => {
            match (key, value) {
                (Some(key), Some(value)) => {
                    let mut updated = cfg.clone();
                    let ok = match key.as_str() {
                        "model" => { updated.model.model = value.clone(); true }
                        "base_url" => { updated.model.base_url = value.clone(); true }
                        "api_key" => { updated.model.api_key = value.clone(); true }
                        "light_model" => { updated.model.light_model = Some(value.clone()); true }
                        "port" => {
                            match value.parse::<u16>() {
                                Ok(p) => { updated.server.port = p; true }
                                Err(_) => { println!("端口必须是 1-65535 的数字"); false }
                            }
                        }
                        "max_tokens" => {
                            match value.parse::<u32>() {
                                Ok(t) => { updated.model.max_tokens = t; true }
                                Err(_) => { println!("max_tokens 必须是数字"); false }
                            }
                        }
                        "evolution" => {
                            match value.as_str() {
                                "on" | "true" | "开启" => { updated.memory.evolution_enabled = true; true }
                                "off" | "false" | "关闭" => { updated.memory.evolution_enabled = false; true }
                                _ => { println!("evolution 可选: on/off"); false }
                            }
                        }
                        _ => { println!("未知配置项: {}（可设置: model, base_url, api_key, port, max_tokens, evolution）", key); false }
                    };
                    if ok {
                        match config::save(&updated) {
                            Ok(()) => println!("✓ {} 已改为 {}", key, value),
                            Err(e) => println!("保存失败: {}", e),
                        }
                    }
                }
                (Some(key), None) => {
                    match key.as_str() {
                        "model" => println!("当前模型: {}", cfg.model.model),
                        "base_url" => println!("API 地址: {}", cfg.model.base_url),
                        "port" => println!("服务端口: {}", cfg.server.port),
                        _ => println!("未知配置项: {}", key),
                    }
                }
                (None, _) => {
                    println!("  🌿 EvoMoss 配置\n");
                    println!("  模型: {}", cfg.model.model);
                    println!("  地址: {}", cfg.model.base_url);
                    println!("  端口: {}", cfg.server.port);
                    println!("  进化: {}", if cfg.memory.evolution_enabled { "开启" } else { "关闭" });
                }
            }
        }

        // ── Interactive CLI or one-shot ─────────────────
        None => {
            let agent = init_agent(&cfg).await;

            if let Some(message) = cli.message {
                // Non-interactive mode (pipe / one-shot)
                let mut agent = agent;
                let response = agent.chat(&message).await;
                println!("{}", response);
            } else {
                // Interactive REPL
                run_repl(agent).await;
            }
        }
    }
}

// ── Agent Initialization ────────────────────────────────────

async fn init_agent(cfg: &AppConfig) -> agent::Agent {
    let db = rusqlite::Connection::open(config::db_path())
        .expect("数据库初始化失败");
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
        .expect("数据库配置失败");

    let llm = llm::LlmClient::new(cfg.model.clone());
    let memory = memory::MemoryBank::new(db, config::skills_dir())
        .expect("经验系统初始化失败");
    let tools = tools::ToolRegistry::new();

    let session_db = rusqlite::Connection::open(config::db_path())
        .expect("数据库初始化失败");
    session_db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")
        .expect("数据库配置失败");

    let sessions = store::SessionStore::new(
        session_db,
        config::sessions_dir(),
    ).expect("会话系统初始化失败");

    // Resume last session or create new one
    let session_id = match sessions.list() {
        Ok(sessions) if !sessions.is_empty() => {
            // Resume the most recently updated session
            sessions[0].id.clone()
        }
        _ => {
            // No sessions exist — create a default one
            let session = sessions.create("新对话", &std::env::current_dir().unwrap_or_default().display().to_string(), &cfg.model.model)
                .unwrap_or_else(|_| {
                    use crate::types::Session;
                    Session {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: "新对话".into(),
                        pinned: false,
                        working_dir: std::env::current_dir().unwrap_or_default().display().to_string(),
                        model: cfg.model.model.clone(),
                        tokens_total: 0,
                        cost_total: 0.0,
                        message_count: 0,
                        created_at: chrono::Utc::now(),
                        updated_at: chrono::Utc::now(),
                    }
                });
            session.id
        }
    };

    agent::Agent::new(llm, memory, tools, sessions, session_id, cfg.memory.clone())
}

// ── Interactive REPL ────────────────────────────────────────

async fn run_repl(mut agent: agent::Agent) {
    use std::io::{self, Write};

    println!();
    println!("  🌿 EvoMoss — 会进化的 AI 助手");
    println!("  输入 /help 查看命令，或直接跟我说话。Ctrl+C 退出");
    println!();

    loop {
        print!("你：");
        io::stdout().flush().unwrap();

        let mut input = String::new();
        match io::stdin().read_line(&mut input) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }

        let trimmed = input.trim();
        if trimmed.is_empty() { continue; }
        if trimmed == "exit" || trimmed == "quit" { break; }

        print!("🌿 ");
        io::stdout().flush().unwrap();

        let response = agent.chat(trimmed).await;
        // Print footer (token count + cost) which is not streamed
        // The text content was already printed via streaming callback
        if let Some(pos) = response.rfind("\n（") {
            if response.ends_with('）') {
                println!("{}", &response[pos..]);
            }
        }

        println!();

        // Try evolve periodically (self-rate-limited inside Agent)
        let _ = agent.try_evolve();
    }

    println!("再见 👋");
}
