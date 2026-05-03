// Config — load, save, first-run onboarding

use crate::types::AppConfig;
use std::fs;
use std::path::PathBuf;

const APP_DIR: &str = ".evomoss";

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn app_dir() -> PathBuf {
    home().join(APP_DIR)
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.toml")
}

pub fn sessions_dir() -> PathBuf {
    let d = app_dir().join("sessions");
    fs::create_dir_all(&d).ok();
    d
}

pub fn crons_dir() -> PathBuf {
    let d = app_dir().join("crons");
    fs::create_dir_all(&d).ok();
    d
}

pub fn skills_dir() -> PathBuf {
    let d = app_dir().join("skills");
    fs::create_dir_all(&d).ok();
    d
}

pub fn db_path() -> PathBuf {
    let d = app_dir().join("data");
    fs::create_dir_all(&d).ok();
    d.join("evomoss.db")
}

pub fn is_first_run() -> bool {
    !config_path().exists()
}

pub fn load() -> Result<AppConfig, String> {
    let path = config_path();
    if !path.exists() {
        let cfg = default_config();
        save(&cfg)?;
        return Ok(cfg);
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读配置失败: {}", e))?;
    toml::from_str(&raw).map_err(|e| format!("配置格式错误: {}", e))
}

pub fn save(cfg: &AppConfig) -> Result<(), String> {
    let dir = app_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {}", e))?;
    let raw = toml::to_string_pretty(cfg).map_err(|e| format!("序列化失败: {}", e))?;
    let path = config_path();
    fs::write(&path, raw).map_err(|e| format!("写入配置失败: {}", e))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

pub fn default_config() -> AppConfig {
    use crate::types::*;
    AppConfig {
        model: ModelConfig {
            api_key: String::new(),
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-4o".into(),
            anthropic_format: false,
            max_tokens: 8192,
            light_model: None,
        },
        memory: MemoryConfig::default(),
        server: ServerConfig::default(),
        display: DisplayConfig::default(),
    }
}

/// Interactive first-run onboarding — returns configured AppConfig
pub fn onboarding() -> Result<AppConfig, String> {
    use std::io::{self, Write};

    println!();
    println!("  🌿 EvoMoss — 会进化的 AI 助手");
    println!("  首次使用，3 步搞定");
    println!();

    // Step 1: Provider
    println!("  [1/3] 选择 AI 大脑");
    println!("    1) OpenAI (GPT-4o)");
    println!("    2) Anthropic (Claude)");
    println!("    3) DeepSeek");
    println!("    4) 其他 OpenAI 兼容（Kimi、通义等）");
    print!("  > ");
    io::stdout().flush().map_err(|e| e.to_string())?;

    let mut input = String::new();
    io::stdin().read_line(&mut input).map_err(|e| e.to_string())?;
    let choice: u8 = input.trim().parse().unwrap_or(0);

    let (base_url, model, anthropic) = match choice {
        1 => ("https://api.openai.com/v1".into(), "gpt-4o".into(), false),
        2 => ("https://api.anthropic.com/v1".into(), "claude-sonnet-4-20250514".into(), true),
        3 => ("https://api.deepseek.com".into(), "deepseek-chat".into(), false),
        4 => {
            print!("  API 地址：");
            io::stdout().flush().map_err(|e| e.to_string())?;
            let mut url = String::new();
            io::stdin().read_line(&mut url).map_err(|e| e.to_string())?;
            print!("  模型名称：");
            io::stdout().flush().map_err(|e| e.to_string())?;
            let mut m = String::new();
            io::stdin().read_line(&mut m).map_err(|e| e.to_string())?;
            (url.trim().into(), m.trim().into(), false)
        }
        _ => ("https://api.openai.com/v1".into(), "gpt-4o".into(), false),
    };

    // Step 2: API Key
    println!();
    println!("  [2/3] API 密钥");
    println!("    去对应平台注册 → 找到 API Keys → 创建新密钥 → 粘贴在下面");
    print!("  > ");
    io::stdout().flush().map_err(|e| e.to_string())?;

    let mut key = String::new();
    io::stdin().read_line(&mut key).map_err(|e| e.to_string())?;
    let api_key = key.trim().to_string();

    if api_key.is_empty() {
        return Err("API 密钥不能为空".into());
    }

    // Step 3: Done
    println!();
    println!("  [3/3] ✓ 设置完成！");
    println!("  输入 /help 查看所有命令，或直接跟我说点什么。");
    println!();

    let cfg = crate::types::AppConfig {
        model: crate::types::ModelConfig {
            api_key,
            base_url,
            model,
            anthropic_format: anthropic,
            max_tokens: 8192,
            light_model: None,
        },
        memory: Default::default(),
        server: Default::default(),
        display: Default::default(),
    };

    save(&cfg)?;
    Ok(cfg)
}
