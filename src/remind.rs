// Remind — natural language scheduling + cron-based execution
// 用户说「每天早上9点xxx」，系统自动创建定时提醒



use crate::types::{NotifyChannel, Reminder};
use chrono::Utc;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

pub struct ReminderStore {
    crons_dir: PathBuf,
}

impl ReminderStore {
    pub fn new(crons_dir: PathBuf) -> Self {
        fs::create_dir_all(&crons_dir).ok();
        Self { crons_dir }
    }

    /// Create a reminder from natural language
    pub fn create(&self, natural: &str, prompt: &str, channel: NotifyChannel) -> Result<Reminder, String> {
        let id = format!("remind-{}", uuid::Uuid::new_v4().to_string().split('-').next().unwrap_or("x"));

        // Parse natural language to cron expression
        let cron = natural_to_cron(natural)
            .ok_or_else(|| format!(
                "暂时还听不懂「{}」这种时间表达。支持：每分钟 / 每小时 / 每天[早上9点] / 每周X / 每月 / 工作日。你也可以直接写 cron 表达式。",
                natural
            ))?;

        let reminder = Reminder {
            id: id.clone(),
            name: generate_name(prompt),
            prompt: prompt.into(),
            schedule: cron,
            natural: natural.into(),
            enabled: true,
            channel,
            last_run: None,
            last_result: None,
            last_tokens: None,
            created_at: Utc::now(),
        };

        // Save to folder
        let folder = self.crons_dir.join(&id);
        fs::create_dir_all(&folder).map_err(|e| format!("创建失败: {}", e))?;

        let cron_toml = format!(
            "name = {}\n\
             prompt = {}\n\
             schedule = {}\n\
             natural = {}\n\
             enabled = true\n\
             channel = \"{}\"\n\
             created_at = \"{}\"\n",
            toml_escape(&reminder.name),
            toml_escape(&reminder.prompt),
            toml_escape(&reminder.schedule),
            toml_escape(&reminder.natural),
            match reminder.channel {
                NotifyChannel::Cli => "cli",
                NotifyChannel::Web => "web",
            },
            reminder.created_at.to_rfc3339(),
        );

        fs::write(folder.join("cron.toml"), cron_toml)
            .map_err(|e| format!("写入失败: {}", e))?;

        // Write prompt as markdown
        fs::write(folder.join("prompt.md"), &reminder.prompt)
            .map_err(|e| format!("写入失败: {}", e))?;

        Ok(reminder)
    }

    /// List all reminders
    pub fn list(&self) -> Result<Vec<Reminder>, String> {
        let mut reminders = Vec::new();

        let entries = fs::read_dir(&self.crons_dir)
            .map_err(|e| format!("读取目录失败: {}", e))?;

        for entry in entries.filter_map(|e| e.ok()) {
            let cron_file = entry.path().join("cron.toml");
            if !cron_file.exists() { continue; }

            let content = fs::read_to_string(&cron_file)
                .map_err(|e| format!("读取失败: {}", e))?;

            if let Some(rem) = parse_cron_toml(&content) {
                let id = entry.file_name().to_string_lossy().to_string();
                let mut r = rem;
                r.id = id;
                reminders.push(r);
            }
        }

        Ok(reminders)
    }

    /// Disable a reminder
    #[allow(dead_code)]
    pub fn disable(&self, id: &str) -> Result<(), String> {
        let folder = self.crons_dir.join(id);
        let cron_file = folder.join("cron.toml");
        if !cron_file.exists() { return Err("提醒不存在".into()); }

        let content = fs::read_to_string(&cron_file)
            .map_err(|e| format!("读取失败: {}", e))?;

        let updated = content.replace("enabled = true", "enabled = false");
        fs::write(cron_file, updated).map_err(|e| format!("更新失败: {}", e))?;

        Ok(())
    }

    /// Mark reminder as executed (update last_run timestamp, keep enabled)
    pub fn mark_executed(&self, id: &str, result_summary: &str) -> Result<(), String> {
        let folder = self.crons_dir.join(id);
        let cron_file = folder.join("cron.toml");
        if !cron_file.exists() { return Err("提醒不存在".into()); }

        let content = fs::read_to_string(&cron_file)
            .map_err(|e| format!("读取失败: {}", e))?;

        let now = Utc::now().to_rfc3339();
        let mut updated = content;

        // Update or add last_run
        if updated.contains("last_run = ") {
            let re = regex::Regex::new(r#"last_run = "[^"]*""#).unwrap();
            updated = re.replace(&updated, &format!("last_run = \"{}\"", now)).to_string();
        } else {
            updated.push_str(&format!("last_run = \"{}\"\n", now));
        }

        fs::write(cron_file, updated).map_err(|e| format!("更新失败: {}", e))?;

        // Write result summary
        let result_path = folder.join("last_result.txt");
        fs::write(result_path, truncate_str(result_summary, 500))
            .map_err(|e| format!("写入结果失败: {}", e))?;

        Ok(())
    }

    /// Remove a reminder
    #[allow(dead_code)]
    pub fn remove(&self, id: &str) -> Result<(), String> {
        let folder = self.crons_dir.join(id);
        if folder.exists() {
            fs::remove_dir_all(folder).map_err(|e| format!("删除失败: {}", e))?;
        }
        Ok(())
    }

    /// Get reminders that should run now
    pub fn due_now(&self) -> Result<Vec<Reminder>, String> {
        let reminders = self.list()?;
        let now = chrono::Local::now();

        Ok(reminders
            .into_iter()
            .filter(|r| {
                if !r.enabled { return false; }

                // Skip if already ran within the last 2 minutes (prevent double execution)
                if let Some(last) = r.last_run {
                    let last_local = last.with_timezone(&chrono::Local);
                    if (now - last_local).num_seconds() < 120 { return false; }
                }

                // Check if cron schedule's previous trigger point is within the last 60s,
                // and we haven't already executed near that trigger point.
                if let Ok(schedule) = cron::Schedule::from_str(&r.schedule) {
                    let lookback = now - chrono::Duration::minutes(2);
                    if let Some(prev) = schedule.after(&lookback).next() {
                        if prev > now { return false; }
                        let due = (now - prev).num_seconds() < 60;
                        let already_ran = r.last_run
                            .map(|t| {
                                let t_local = t.with_timezone(&chrono::Local);
                                (prev - t_local).num_seconds().abs() < 30
                            })
                            .unwrap_or(false);
                        return due && !already_ran;
                    }
                }
                false
            })
            .collect())
    }

    /// Format reminder list for user display
    pub fn format_list(&self) -> String {
        match self.list() {
            Ok(reminders) => {
                if reminders.is_empty() {
                    return "还没有定时提醒。跟我说「每天早上9点xxx」就能创建。".into();
                }

                let mut lines = vec!["🕐 定时提醒：\n".to_string()];
                for r in &reminders {
                    let status = if r.enabled { "🟢" } else { "⏸" };
                    let last = r.last_run
                        .map(|t| t.format("%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "未执行".into());
                    lines.push(format!(
                        "  {} {}  {}  上次: {}",
                        status, r.natural, r.name, last
                    ));
                }
                lines.join("\n")
            }
            Err(_) => "读取提醒列表失败".into(),
        }
    }
}

// ── Natural Language → Cron ─────────────────────────────────

fn natural_to_cron(input: &str) -> Option<String> {
    let lower = input.to_lowercase();

    // Accept raw cron (5 fields with digits/star/slash/comma/dash)
    let field_count = input.split_whitespace().count();
    if field_count == 5 && input.chars().all(|c| "0123456789*/,- ".contains(c)) {
        return Some(input.to_string());
    }

    // "每N分钟" / "每N小时"
    if let Some(cap) = regex::Regex::new(r"每\s*(\d+)\s*分钟").ok().and_then(|r| r.captures(&lower)) {
        if let Ok(n) = cap[1].parse::<u32>() {
            if n >= 1 && n < 60 { return Some(format!("*/{} * * * *", n)); }
        }
    }
    if let Some(cap) = regex::Regex::new(r"每\s*(\d+)\s*小时").ok().and_then(|r| r.captures(&lower)) {
        if let Ok(n) = cap[1].parse::<u32>() {
            if n >= 1 && n < 24 { return Some(format!("0 */{} * * *", n)); }
        }
    }

    // Common patterns
    if lower.contains("每分钟") { return Some("* * * * *".into()); }
    if lower.contains("每小时") { return Some("0 * * * *".into()); }

    // "每天早上9点" / "每天9点"
    if lower.contains("每天") {
        if let Some(hour) = extract_hour(&lower) {
            return Some(format!("0 {} * * *", hour));
        }
        return Some("0 9 * * *".into()); // explicit default for "每天"
    }

    // "每周一到周五早上9点"
    let weekday_map = [
        ("一", "1"), ("二", "2"), ("三", "3"), ("四", "4"),
        ("五", "5"), ("六", "6"), ("日", "0"), ("天", "0"),
    ];

    for (day_name, day_num) in &weekday_map {
        if lower.contains(&format!("每周{}", day_name)) {
            if let Some(hour) = extract_hour(&lower) {
                return Some(format!("0 {} * * {}", hour, day_num));
            }
            return Some(format!("0 9 * * {}", day_num));
        }
    }

    // "每个工作日" (Mon-Fri) / "周末"
    if lower.contains("工作日") || lower.contains("周一到周五") {
        if let Some(hour) = extract_hour(&lower) {
            return Some(format!("0 {} * * 1-5", hour));
        }
        return Some("0 9 * * 1-5".into());
    }
    if lower.contains("周末") {
        if let Some(hour) = extract_hour(&lower) {
            return Some(format!("0 {} * * 0,6", hour));
        }
        return Some("0 9 * * 0,6".into());
    }

    // "每周" general
    if lower.contains("每周") {
        if let Some(hour) = extract_hour(&lower) {
            return Some(format!("0 {} * * 1", hour));
        }
        return Some("0 9 * * 1".into());
    }

    // "每月"
    if lower.contains("每月") {
        if let Some(hour) = extract_hour(&lower) {
            return Some(format!("0 {} 1 * *", hour));
        }
        return Some("0 9 1 * *".into());
    }

    // Unknown expression — fail loudly instead of silently picking 9am.
    None
}

fn extract_hour(s: &str) -> Option<u32> {
    // Match "早上9点", "9点", "上午10点", "下午3点"
    let re = regex::Regex::new(r"(\d+)[点时:]").ok()?;

    if let Some(cap) = re.captures(s) {
        let hour: u32 = cap[1].parse().ok()?;
        // Handle "下午" → +12
        if s.contains("下午") || s.contains("晚上") || s.contains("夜里") || s.contains("夜晚") {
            return Some(if hour == 12 { 0 } else if hour < 12 { hour + 12 } else { hour });
        }
        return Some(hour);
    }

    // Time like "09:00" or "21:00"
    let re2 = regex::Regex::new(r"(\d{1,2}):(\d{2})").ok()?;
    if let Some(cap) = re2.captures(s) {
        return cap[1].parse().ok();
    }

    None
}

fn generate_name(prompt: &str) -> String {
    let words: Vec<&str> = prompt.split_whitespace().take(4).collect();
    words.join("-")
}

/// UTF-8 safe truncation
fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { return s.to_string(); }
    s.chars().take(max_chars).collect()
}

fn parse_cron_toml(content: &str) -> Option<Reminder> {
    let get_val = |key: &str| -> Option<String> {
        content.lines()
            .find(|l| l.starts_with(&format!("{} = ", key)))
            .and_then(|l| {
                let parts: Vec<&str> = l.splitn(2, '=').collect();
                if parts.len() < 2 { return None; }
                let v = parts[1].trim().trim_matches('"').to_string();
                if v.is_empty() { return None; }
                Some(v)
            })
    };

    Some(Reminder {
        id: String::new(),
        name: get_val("name")?,
        prompt: get_val("prompt")?,
        schedule: get_val("schedule")?,
        natural: get_val("natural")?,
        enabled: content.contains("enabled = true"),
        channel: match get_val("channel").as_deref() {
            Some("web") => NotifyChannel::Web,
            _ => NotifyChannel::Cli,
        },
        last_run: get_val("last_run").and_then(|s| s.parse().ok()),
        last_result: None,
        last_tokens: None,
        created_at: get_val("created_at").and_then(|s| s.parse().ok()).unwrap_or_else(Utc::now),
    })
}

fn toml_escape(s: &str) -> String {
    if s.contains('"') || s.contains('\\') || s.contains('\n') {
        format!("{:?}", s) // Rust debug format gives proper escaping
    } else {
        format!("\"{}\"", s)
    }
}
