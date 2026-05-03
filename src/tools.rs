// Tool system — 12 built-in tools, trait + registry



use crate::types::{ToolDef, ToolResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Command;
use async_trait::async_trait;

// ── Trait ───────────────────────────────────────────────────

#[async_trait]
pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    async fn execute(&self, args: &str) -> Result<String, String>;
}

// ── Registry ────────────────────────────────────────────────

pub struct ToolRegistry {
    tools: HashMap<String, Box<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        let mut reg = Self { tools: HashMap::new() };

        reg.register(Box::new(TerminalTool));
        reg.register(Box::new(FileReadTool));
        reg.register(Box::new(FileWriteTool));
        reg.register(Box::new(FileEditTool));
        reg.register(Box::new(GlobTool));
        reg.register(Box::new(GrepTool));
        reg.register(Box::new(WebSearchTool));
        reg.register(Box::new(WebFetchTool));
        reg.register(Box::new(AskUserTool));
        reg.register(Box::new(InvokeSkillTool));
        reg.register(Box::new(ScheduleTool));
        reg.register(Box::new(ConfigTool));

        reg
    }

    fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.def().name.clone();
        self.tools.insert(name, tool);
    }

    pub fn all_defs(&self) -> Vec<ToolDef> {
        self.tools.values().map(|t| t.def()).collect()
    }

    pub async fn execute(&self, name: &str, args: &str) -> ToolResult {
        match self.tools.get(name) {
            Some(tool) => match tool.execute(args).await {
                Ok(output) => ToolResult { output, success: true },
                Err(e) => ToolResult { output: e, success: false },
            },
            None => ToolResult {
                output: format!("未知工具: {}", name),
                success: false,
            },
        }
    }
}

// ── Tool Implementations ────────────────────────────────────

/// UTF-8 safe truncation — cuts at char boundary, never panics on multi-byte chars
fn char_indices_truncate(s: &str, max_bytes: usize) -> &str {
    match s.char_indices().take_while(|(i, _)| *i < max_bytes).last() {
        Some((i, c)) => &s[..i + c.len_utf8()],
        None => "",
    }
}

// ── Sandbox helpers ─────────────────────────────────────────

/// Check if a hostname is safe to fetch from. Rejects localhost-ish names,
/// IP literals in private ranges, and hostnames that resolve to private IPs.
fn host_is_safe(host: &str, port: u16) -> bool {
    let lower = host.to_ascii_lowercase();
    if matches!(lower.as_str(), "localhost" | "ip6-localhost" | "ip6-loopback") {
        return false;
    }
    if lower.ends_with(".local") || lower.ends_with(".internal") || lower.ends_with(".localhost") {
        return false;
    }

    // Strip [..] from IPv6 literal forms before parsing
    let ip_candidate = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);

    if let Ok(ip) = ip_candidate.parse::<std::net::IpAddr>() {
        return !is_ip_private(&ip);
    }

    // Hostname: resolve and verify every address
    use std::net::ToSocketAddrs;
    match (host, port).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            !addrs.is_empty() && addrs.iter().all(|sa| !is_ip_private(&sa.ip()))
        }
        Err(_) => false,
    }
}

/// SSRF guard: reject non-http(s) schemes and URLs resolving to private/loopback/link-local addresses
pub(crate) fn validate_public_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("URL 格式错误: {}", e))?;

    match parsed.scheme() {
        "http" | "https" => {}
        s => return Err(format!("仅允许 http/https，拒绝 scheme: {}", s)),
    }

    let host = parsed.host_str().ok_or("URL 缺少 host")?;
    let port = parsed.port_or_known_default().unwrap_or(80);

    if !host_is_safe(host, port) {
        return Err(format!("拒绝访问内网/本地地址: {}", host));
    }

    Ok(())
}

fn is_ip_private(ip: &std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                // 100.64.0.0/10 Carrier-grade NAT
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
                // 169.254.0.0/16 (link-local already covered, but be explicit)
                || (v4.octets()[0] == 169 && v4.octets()[1] == 254)
                // 0.0.0.0/8
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7 ULA
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // fe80::/10 link-local
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                // IPv4-mapped: ::ffff:a.b.c.d — check embedded v4
                || v6.to_ipv4_mapped().map(|v4| {
                    let ipv4 = IpAddr::V4(v4);
                    is_ip_private(&ipv4)
                }).unwrap_or(false)
        }
    }
}

/// Only allow paths under CWD or under ~/.evomoss. Strict — non-existing paths
/// must have a canonicalizable parent, otherwise we reject (no falling back to
/// the raw path, which would let `../foo` slip past when CWD is broad).
fn is_path_allowed(p: &str) -> bool {
    let path = std::path::Path::new(p);
    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let home_evo = match dirs::home_dir() {
        Some(h) => h.join(".evomoss"),
        None => return false,
    };

    let abs = match path.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // Non-existing path (e.g. about-to-be-written file): require the
            // parent to canonicalize, then attach file_name. Reject if either
            // step fails.
            let parent = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => &cwd,
            };
            let canon_parent = match parent.canonicalize() {
                Ok(p) => p,
                Err(_) => return false,
            };
            match path.file_name() {
                Some(name) => canon_parent.join(name),
                None => return false,
            }
        }
    };

    abs.starts_with(&cwd) || abs.starts_with(&home_evo)
}

const TERMINAL_DENY: &[&str] = &[
    "rm -rf /",
    "rm  -rf  /",
    "mkfs",
    "dd if=",
    ":(){",
    "shutdown",
    "reboot",
    "halt",
    ">/dev/sda",
    "chmod -R 000",
];

fn terminal_check(cmd: &str) -> Result<(), String> {
    let l = cmd.to_lowercase();
    for kw in TERMINAL_DENY {
        if l.contains(kw) {
            return Err(format!("拒绝执行高危命令: {}", kw));
        }
    }
    if std::env::var("EVOMOSS_ALLOW_TERMINAL").as_deref() != Ok("1") {
        return Err("Terminal 工具默认禁用，设 EVOMOSS_ALLOW_TERMINAL=1 启用".into());
    }
    Ok(())
}

struct TerminalTool;

#[async_trait]
impl Tool for TerminalTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "terminal".into(),
            description: "执行 shell 命令".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的命令" },
                    "cwd": { "type": "string", "description": "工作目录（可选）" }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let cmd = v["command"].as_str().ok_or("缺少 command")?;
        let cwd = v["cwd"].as_str();

        terminal_check(cmd)?;
        if let Some(dir) = cwd {
            if !is_path_allowed(dir) {
                return Err(format!("cwd 越界，仅允许 cwd 和 ~/.evomoss 下: {}", dir));
            }
        }

        let mut command = if cfg!(target_os = "windows") {
            let mut c = Command::new("cmd");
            c.args(["/C", cmd]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", cmd]);
            c
        };

        if let Some(dir) = cwd {
            command.current_dir(dir);
        }

        let output = command.output().map_err(|e| format!("执行失败: {}", e))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut result = String::new();

        if !stdout.is_empty() { result.push_str(&stdout); }
        if !stderr.is_empty() {
            if !result.is_empty() { result.push('\n'); }
            result.push_str(&stderr);
        }

        // Truncate to 3000 chars (UTF-8 safe, token saving)
        if result.len() > 3000 {
            let truncated = char_indices_truncate(&result, 3000);
            let total = result.chars().count();
            result = format!("{}\n... (输出过长，已截断，共 {} 字符)", truncated, total);
        }

        Ok(result)
    }
}

// ── FileRead ────────────────────────────────────────────────

struct FileReadTool;

#[async_trait]
impl Tool for FileReadTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "file_read".into(),
            description: "读取文件内容".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件路径" },
                    "start_line": { "type": "integer", "description": "起始行（可选）" },
                    "end_line": { "type": "integer", "description": "结束行（可选）" }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let path = v["path"].as_str().ok_or("缺少 path")?;
        if !is_path_allowed(path) {
            return Err(format!("路径越界，仅允许 cwd 和 ~/.evomoss 下: {}", path));
        }

        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;

        let lines: Vec<&str> = content.lines().collect();
        let start = v["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let end = v["end_line"].as_u64().unwrap_or(lines.len() as u64).min(lines.len() as u64) as usize;

        let selected: Vec<&str> = lines.iter().skip(start - 1).take(end - start + 1).copied().collect();
        let mut result = format!("文件: {} (行 {}-{}, 共 {} 行)\n", path, start, end, lines.len());
        for (i, line) in selected.iter().enumerate() {
            result.push_str(&format!("{:>4} | {}\n", start + i, line));
        }

        // Truncate large files (UTF-8 safe)
        if result.len() > 5000 {
            result = format!("{}\n... (文件过长，已截断)", char_indices_truncate(&result, 5000));
        }

        Ok(result)
    }
}

// ── FileWrite ───────────────────────────────────────────────

struct FileWriteTool;

#[async_trait]
impl Tool for FileWriteTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "file_write".into(),
            description: "写入文件（创建或覆盖）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件路径" },
                    "content": { "type": "string", "description": "文件内容" }
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let path = v["path"].as_str().ok_or("缺少 path")?;
        let content = v["content"].as_str().ok_or("缺少 content")?;
        if !is_path_allowed(path) {
            return Err(format!("路径越界，仅允许 cwd 和 ~/.evomoss 下: {}", path));
        }

        // Create parent dirs
        if let Some(parent) = std::path::Path::new(path).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建目录失败: {}", e))?;
        }

        tokio::fs::write(path, content)
            .await
            .map_err(|e| format!("写入失败: {}", e))?;

        Ok(format!("✓ 已写入 {}", path))
    }
}

// ── FileEdit ────────────────────────────────────────────────

struct FileEditTool;

#[async_trait]
impl Tool for FileEditTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "file_edit".into(),
            description: "精确替换文件中的文本".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件路径" },
                    "old": { "type": "string", "description": "要替换的原文（必须完全匹配）" },
                    "new": { "type": "string", "description": "替换后的文本" }
                },
                "required": ["path", "old", "new"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let path = v["path"].as_str().ok_or("缺少 path")?;
        let old = v["old"].as_str().ok_or("缺少 old")?;
        let new = v["new"].as_str().ok_or("缺少 new")?;
        if !is_path_allowed(path) {
            return Err(format!("路径越界，仅允许 cwd 和 ~/.evomoss 下: {}", path));
        }

        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;

        if !content.contains(old) {
            return Err("找不到要替换的文本，请确保完全匹配".into());
        }

        let replaced = content.replacen(old, new, 1);
        tokio::fs::write(path, replaced)
            .await
            .map_err(|e| format!("写入失败: {}", e))?;

        Ok(format!("✓ 已替换 {} 中的文本", path))
    }
}

// ── Glob ────────────────────────────────────────────────────

struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "glob".into(),
            description: "按模式搜索文件".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "搜索模式，如 **/*.rs" },
                    "dir": { "type": "string", "description": "搜索目录（可选，默认当前目录）" }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let pattern = v["pattern"].as_str().ok_or("缺少 pattern")?;
        let dir = v.get("dir").and_then(|v| v.as_str()).unwrap_or(".");
        if !is_path_allowed(dir) {
            return Err(format!("路径越界，仅允许 cwd 和 ~/.evomoss 下: {}", dir));
        }

        let paths: Vec<String> = glob::glob(&format!("{}/{}", dir, pattern))
            .map_err(|e| format!("模式错误: {}", e))?
            .filter_map(|p| p.ok())
            .take(50) // Max 50 results
            .map(|p| p.display().to_string())
            .collect();

        if paths.is_empty() {
            Ok("未找到匹配的文件".into())
        } else {
            Ok(format!("找到 {} 个文件:\n{}", paths.len(), paths.join("\n")))
        }
    }
}

// ── Grep ────────────────────────────────────────────────────

struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "grep".into(),
            description: "搜索文件内容（支持正则表达式）".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "搜索的正则表达式" },
                    "path": { "type": "string", "description": "搜索路径（可选）" },
                    "file_pattern": { "type": "string", "description": "文件过滤模式，如 *.rs（可选）" }
                },
                "required": ["pattern"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let pattern = v["pattern"].as_str().ok_or("缺少 pattern")?;
        let path = v["path"].as_str().unwrap_or(".");
        if !is_path_allowed(path) {
            return Err(format!("路径越界，仅允许 cwd 和 ~/.evomoss 下: {}", path));
        }
        let file_pattern = v["file_pattern"].as_str().unwrap_or("*");

        let re = regex::Regex::new(pattern).map_err(|e| format!("正则错误: {}", e))?;

        let glob_expr = if file_pattern == "*" {
            format!("{}/**/*", path)
        } else {
            format!("{}/**/*.{}", path, file_pattern.trim_start_matches("*."))
        };
        let walk = glob::glob(&glob_expr).unwrap_or_else(|_| glob::glob(path).unwrap());

        let mut results = Vec::new();
        for entry in walk.filter_map(|e| e.ok()).take(200) {
            if let Ok(content) = std::fs::read_to_string(&entry) {
                for (i, line) in content.lines().enumerate() {
                    if re.is_match(line) {
                        results.push(format!("{}:{}: {}", entry.display(), i + 1, line.trim()));
                        if results.len() >= 50 { break; }
                    }
                }
            }
            if results.len() >= 50 { break; }
        }

        if results.is_empty() {
            Ok("未找到匹配内容".into())
        } else {
            Ok(format!("找到 {} 处匹配:\n{}", results.len(), results.join("\n")))
        }
    }
}

// ── WebSearch (stub — needs real search API) ────────────────

struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "web_search".into(),
            description: "搜索互联网".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "搜索关键词" }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let query = v["query"].as_str().ok_or("缺少 query")?;

        // Fixed endpoint, but still guard in case future edits make it configurable
        validate_public_url("https://api.duckduckgo.com/")?;

        // Use DuckDuckGo instant answer API (free, no key needed)
        let client = reqwest::Client::new();
        let resp = client
            .get("https://api.duckduckgo.com/")
            .query(&[
                ("q", query),
                ("format", "json"),
                ("no_html", "1"),
                ("skip_disambig", "1"),
            ])
            .send()
            .await
            .map_err(|e| format!("搜索失败: {}", e))?;

        let data: Value = resp.json().await.map_err(|e| format!("解析失败: {}", e))?;

        let abstract_text = data["AbstractText"].as_str().unwrap_or("");
        let answer = data["Answer"].as_str().unwrap_or("");

        let mut result = String::new();
        if !answer.is_empty() { result.push_str(answer); }
        if !abstract_text.is_empty() {
            if !result.is_empty() { result.push('\n'); }
            result.push_str(abstract_text);
        }
        if result.is_empty() {
            result = format!("未找到关于「{}」的结果", query);
        }

        Ok(result)
    }
}

// ── WebFetch ────────────────────────────────────────────────

struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "web_fetch".into(),
            description: "获取网页内容".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "网页地址" }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let url = v["url"].as_str().ok_or("缺少 url")?;

        validate_public_url(url)?;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                // Re-validate each redirect target to prevent redirect-based SSRF.
                let url = attempt.url();
                let host = match url.host_str() {
                    Some(h) => h,
                    None => return attempt.stop(),
                };
                let port = url.port_or_known_default().unwrap_or(80);
                if !host_is_safe(host, port) {
                    return attempt.stop();
                }
                if attempt.previous().len() >= 5 {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| format!("客户端构建失败: {}", e))?;

        let resp = client.get(url)
            .send()
            .await
            .map_err(|e| format!("请求失败: {}", e))?;

        // Re-validate the final URL after redirects
        validate_public_url(resp.url().as_str())?;

        let html = resp.text().await.map_err(|e| format!("读取失败: {}", e))?;

        // Strip HTML tags (basic)
        let text = regex::Regex::new(r"<[^>]+>")
            .unwrap()
            .replace_all(&html, "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        if text.len() > 5000 {
            let truncated = char_indices_truncate(&text, 5000);
            Ok(format!("{}... (内容过长，已截断)", truncated))
        } else {
            Ok(text)
        }
    }
}

// ── AskUser / InvokeSkill ───────────────────────────────────
// These tools' definitions are exposed to the LLM, but execution is intercepted
// in agent.rs because they need access to Agent state (stdin / MemoryBank).
// If something ever calls them through the registry it's a routing bug, so we
// fail loudly instead of silently returning a stub.

struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "ask_user".into(),
            description: "向用户提问确认".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "要问用户的问题" }
                },
                "required": ["question"]
            }),
        }
    }

    async fn execute(&self, _args: &str) -> Result<String, String> {
        Err("ask_user 必须经 Agent 拦截，不应从 ToolRegistry 调用".into())
    }
}

struct InvokeSkillTool;

#[async_trait]
impl Tool for InvokeSkillTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "invoke_skill".into(),
            description: "调用已学习的技能".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill_name": { "type": "string", "description": "技能名称" },
                    "args": { "type": "string", "description": "参数（可选）" }
                },
                "required": ["skill_name"]
            }),
        }
    }

    async fn execute(&self, _args: &str) -> Result<String, String> {
        Err("invoke_skill 必须经 Agent 拦截，不应从 ToolRegistry 调用".into())
    }
}

// ── Schedule (定时提醒) ─────────────────────────────────────

struct ScheduleTool;

#[async_trait]
impl Tool for ScheduleTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "schedule".into(),
            description: "创建定时提醒".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "natural": { "type": "string", "description": "自然语言时间，如「每天早上9点」" },
                    "prompt": { "type": "string", "description": "要执行的任务" },
                    "cron": { "type": "string", "description": "cron 表达式（可选，系统自动从自然语言生成）" }
                },
                "required": ["natural", "prompt"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let natural = v["natural"].as_str().ok_or("缺少 natural")?;
        let prompt = v["prompt"].as_str().ok_or("缺少 prompt")?;

        let store = crate::remind::ReminderStore::new(crate::config::crons_dir());
        let _reminder = store.create(natural, prompt, crate::types::NotifyChannel::Cli)?;

        Ok(format!("✓ 定时提醒已创建: {} — {}", natural, prompt))
    }
}

// ── Config (修改配置) ───────────────────────────────────────

struct ConfigTool;

#[async_trait]
impl Tool for ConfigTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "config".into(),
            description: "查看或修改配置".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "配置项，如 model、server.port" },
                    "value": { "type": "string", "description": "新值（不填则查看当前值）" }
                },
                "required": ["key"]
            }),
        }
    }

    async fn execute(&self, args: &str) -> Result<String, String> {
        let v: Value = serde_json::from_str(args).map_err(|e| format!("参数错误: {}", e))?;
        let key = v["key"].as_str().ok_or("缺少 key")?;
        let value = v.get("value").and_then(|v| v.as_str());

        match value {
            Some(val) => {
                let mut cfg = crate::config::load()?;
                match key {
                    "model" => cfg.model.model = val.to_string(),
                    "light_model" => cfg.model.light_model = Some(val.to_string()),
                    "max_tokens" => {
                        cfg.model.max_tokens = val.parse()
                            .map_err(|e: std::num::ParseIntError| format!("数字错误: {}", e))?;
                    }
                    // api_key / base_url 等敏感字段必须由用户在 CLI 显式修改，工具拒写
                    "api_key" | "base_url" => {
                        return Err(format!("出于安全考虑，{} 只能用 `evomoss config {} <值>` 修改", key, key));
                    }
                    _ => return Err(format!("未知配置项: {}", key)),
                }
                crate::config::save(&cfg)?;
                Ok(format!("✓ {} 已改为 {}", key, val))
            }
            None => {
                let cfg = crate::config::load()?;
                let val = match key {
                    "model" => cfg.model.model.clone(),
                    "base_url" => cfg.model.base_url.clone(),
                    _ => return Err(format!("未知配置项: {}", key)),
                };
                Ok(format!("当前 {}: {}", key, val))
            }
        }
    }
}
