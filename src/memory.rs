// Memory Bank — the brain. Skill + Trace + 5 evolution operations.
// 路由是它，进化是它，省 token 也是它。

mod evolution;

use crate::types::*;
use chrono::Utc;
use rusqlite::{params, Connection, Row};
use std::path::PathBuf;

pub(crate) const SKILL_COLS: &str = "name, description, instructions, trigger_patterns, relevant_tools, source, usage_count, success_count, total_tokens, avg_tokens, pass_rate, preconditions, expected_effects, last_used, created_at";

pub(crate) fn skill_from_row(row: &Row) -> rusqlite::Result<Skill> {
    let triggers_str: String = row.get(3)?;
    let tools_str: String = row.get(4)?;
    let source_str: String = row.get(5)?;
    let preconditions_str: String = row.get(11)?;
    let effects_str: String = row.get(12)?;
    let last_used: Option<String> = row.get(13)?;
    let created_at: String = row.get(14)?;

    let source = match source_str.as_str() {
        "user" => SkillSource::User,
        "evolved" => SkillSource::Evolved,
        _ => SkillSource::BuiltIn,
    };

    Ok(Skill {
        name: row.get(0)?,
        description: row.get(1)?,
        instructions: row.get(2)?,
        trigger_patterns: serde_json::from_str(&triggers_str).unwrap_or_default(),
        relevant_tools: serde_json::from_str(&tools_str).unwrap_or_default(),
        source,
        stats: SkillStats {
            usage_count: row.get(6)?,
            success_count: row.get(7)?,
            total_tokens: row.get::<_, u64>(8)?,
            last_used: last_used.and_then(|s| s.parse().ok()),
            created_at: created_at.parse().unwrap_or_else(|_| Utc::now()),
        },
        contract: SkillContract {
            preconditions: serde_json::from_str(&preconditions_str).unwrap_or_default(),
            expected_effects: serde_json::from_str(&effects_str).unwrap_or_default(),
            pass_rate: row.get(10)?,
            avg_tokens: row.get(9)?,
        },
    })
}

pub struct MemoryBank {
    db: Connection,
    skills_dir: PathBuf,
}

impl MemoryBank {
    pub fn new(db: Connection, skills_dir: PathBuf) -> Result<Self, String> {
        let bank = Self { db, skills_dir };
        bank.init_tables()?;
        bank.load_user_skills()?;
        Ok(bank)
    }

    fn init_tables(&self) -> Result<(), String> {
        self.db
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS skills (
                    name        TEXT PRIMARY KEY,
                    description TEXT NOT NULL,
                    instructions TEXT NOT NULL,
                    trigger_patterns TEXT NOT NULL,
                    relevant_tools TEXT NOT NULL,
                    source      TEXT NOT NULL,
                    usage_count INTEGER DEFAULT 0,
                    success_count INTEGER DEFAULT 0,
                    total_tokens INTEGER DEFAULT 0,
                    avg_tokens  INTEGER DEFAULT 0,
                    pass_rate   REAL DEFAULT 0.0,
                    preconditions TEXT DEFAULT '[]',
                    expected_effects TEXT DEFAULT '[]',
                    last_used   TEXT,
                    created_at  TEXT NOT NULL,
                    dormant     INTEGER DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS traces (
                    id          TEXT PRIMARY KEY,
                    session_id  TEXT NOT NULL,
                    user_input  TEXT NOT NULL,
                    matched_skill TEXT,
                    steps       TEXT NOT NULL,
                    outcome     TEXT NOT NULL,
                    tokens_total INTEGER DEFAULT 0,
                    duration_ms INTEGER DEFAULT 0,
                    created_at  TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS patterns (
                    tool_sequence TEXT PRIMARY KEY,
                    frequency   INTEGER DEFAULT 0,
                    success_count INTEGER DEFAULT 0,
                    avg_tokens  INTEGER DEFAULT 0,
                    first_seen  TEXT NOT NULL,
                    last_seen   TEXT NOT NULL,
                    evolved_skill TEXT
                );",
            )
            .map_err(|e| format!("初始化数据库失败: {}", e))?;
        Ok(())
    }

    /// Load user-created skills from ~/.evomoss/skills/*/SKILL.md
    fn load_user_skills(&self) -> Result<(), String> {
        if !self.skills_dir.exists() { return Ok(()); }

        let entries = std::fs::read_dir(&self.skills_dir)
            .map_err(|e| format!("读取 skills 目录失败: {}", e))?;

        for entry in entries.filter_map(|e| e.ok()) {
            let skill_file = entry.path().join("SKILL.md");
            if !skill_file.exists() { continue; }

            let raw = std::fs::read_to_string(&skill_file)
                .map_err(|e| format!("读取 {:?} 失败: {}", skill_file, e))?;

            if let Some(skill) = parse_skill_md(&raw, SkillSource::User) {
                let _ = self.upsert_skill(&skill);
            }
        }
        Ok(())
    }
}

// ── Retrieval (路由) ────────────────────────────────────────

impl MemoryBank {
    /// Find the best matching skill for a user input.
    /// Returns (skill, confidence 0.0-1.0) or None.
    pub fn retrieve(&self, user_input: &str) -> Option<(Skill, f64)> {
        let input_lower = user_input.to_lowercase();
        let mut best: Option<(Skill, f64)> = None;

        let sql = format!("SELECT {} FROM skills WHERE dormant = 0", SKILL_COLS);
        let mut stmt = self.db.prepare(&sql).ok()?;
        let rows = stmt.query_map([], skill_from_row).ok()?;

        for row in rows.flatten() {
            let mut score: f64 = 0.0;

            // Trigger pattern matching
            for pattern in &row.trigger_patterns {
                let pat_lower = pattern.to_lowercase();
                if input_lower.contains(&pat_lower) {
                    score += 0.5;
                } else {
                    // Fuzzy: word overlap
                    let overlap = pat_lower
                        .split_whitespace()
                        .filter(|w| input_lower.contains(w))
                        .count() as f64;
                    let total = pat_lower.split_whitespace().count().max(1) as f64;
                    score += 0.3 * (overlap / total);
                }
            }

            // Description similarity
            let desc_lower = row.description.to_lowercase();
            let desc_overlap = desc_lower
                .split_whitespace()
                .filter(|w| input_lower.contains(w))
                .count() as f64;
            let desc_total = desc_lower.split_whitespace().count().max(1) as f64;
            score += 0.2 * (desc_overlap / desc_total);

            // Confidence boost from pass rate
            score *= row.contract.pass_rate.max(0.3);

            // Normalize to 0.0-1.0
            score = score.min(1.0);

            if score > best.as_ref().map(|(_, s)| *s).unwrap_or(0.0) {
                best = Some((row, score));
            }
        }

        best
    }

    /// Get filtered tool list for a skill (token saving embedding point 4)
    pub fn filtered_tools_for(&self, skill: &Skill, all_tools: &[ToolDef]) -> Vec<ToolDef> {
        if skill.relevant_tools.is_empty() {
            return all_tools.to_vec();
        }
        all_tools
            .iter()
            .filter(|t| skill.relevant_tools.contains(&t.name))
            .cloned()
            .collect()
    }

    /// Find a skill by exact name (for invoke_skill tool)
    pub fn find_skill(&self, name: &str) -> Option<Skill> {
        let sql = format!("SELECT {} FROM skills WHERE name = ?1 AND dormant = 0", SKILL_COLS);
        let mut stmt = self.db.prepare(&sql).ok()?;
        stmt.query_row(params![name], skill_from_row).ok()
    }
}

// ── Trace Recording ─────────────────────────────────────────

impl MemoryBank {
    /// Record a task execution trace (raw experience)
    pub fn record_trace(&self, trace: &Trace) -> Result<(), String> {
        let steps_json = serde_json::to_string(&trace.steps)
            .map_err(|e| format!("序列化失败: {}", e))?;

        self.db.execute(
            "INSERT OR REPLACE INTO traces (id, session_id, user_input, matched_skill, steps, outcome, tokens_total, duration_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                trace.id,
                trace.session_id,
                trace.user_input,
                trace.matched_skill,
                steps_json,
                match trace.outcome {
                    Outcome::Success => "success",
                    Outcome::Partial => "partial",
                    Outcome::Failed => "failed",
                },
                trace.tokens_total,
                trace.duration_ms,
                trace.created_at.to_rfc3339(),
            ],
        ).map_err(|e| format!("写入失败: {}", e))?;

        // Update pattern counter
        self.update_pattern(trace)?;

        Ok(())
    }

    fn update_pattern(&self, trace: &Trace) -> Result<(), String> {
        let tool_seq: Vec<String> = trace.steps.iter().map(|s| s.tool_name.clone()).collect();
        if tool_seq.is_empty() { return Ok(()); }

        let key = tool_seq.join("→");
        let now = Utc::now().to_rfc3339();
        let is_success = trace.outcome == Outcome::Success;

        self.db.execute(
            "INSERT INTO patterns (tool_sequence, frequency, success_count, avg_tokens, first_seen, last_seen)
             VALUES (?1, 1, ?2, ?3, ?4, ?4)
             ON CONFLICT(tool_sequence) DO UPDATE SET
                avg_tokens = (avg_tokens * frequency + ?3) / (frequency + 1),
                frequency = frequency + 1,
                success_count = success_count + ?2,
                last_seen = ?4",
            params![
                key,
                is_success as i32,
                trace.tokens_total / trace.steps.len().max(1) as u32,
                now,
            ],
        ).map_err(|e| format!("更新模式失败: {}", e))?;

        Ok(())
    }

    /// Update skill stats after execution
    pub fn update_skill_stats(&self, skill_name: &str, tokens: u32, success: bool) -> Result<(), String> {
        self.db.execute(
            "UPDATE skills SET
                avg_tokens = (avg_tokens * usage_count + ?2) / (usage_count + 1),
                pass_rate = CAST(success_count + ?1 AS REAL) / CAST(usage_count + 1 AS REAL),
                usage_count = usage_count + 1,
                success_count = success_count + ?1,
                total_tokens = total_tokens + ?2,
                last_used = ?3
             WHERE name = ?4",
            params![
                success as i32,
                tokens,
                Utc::now().to_rfc3339(),
                skill_name,
            ],
        ).map_err(|e| format!("更新统计失败: {}", e))?;
        Ok(())
    }
}


// ── Helpers ─────────────────────────────────────────────────

impl MemoryBank {
    fn upsert_skill(&self, skill: &Skill) -> Result<(), String> {
        let triggers = serde_json::to_string(&skill.trigger_patterns).unwrap_or_default();
        let tools = serde_json::to_string(&skill.relevant_tools).unwrap_or_default();
        let preconditions = serde_json::to_string(&skill.contract.preconditions).unwrap_or_default();
        let effects = serde_json::to_string(&skill.contract.expected_effects).unwrap_or_default();
        let source = match skill.source {
            SkillSource::BuiltIn => "builtin",
            SkillSource::User => "user",
            SkillSource::Evolved => "evolved",
        };

        self.db.execute(
            "INSERT INTO skills (name, description, instructions, trigger_patterns, relevant_tools, source, usage_count, success_count, total_tokens, avg_tokens, pass_rate, preconditions, expected_effects, last_used, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(name) DO UPDATE SET
                description = excluded.description,
                instructions = excluded.instructions,
                trigger_patterns = excluded.trigger_patterns,
                relevant_tools = excluded.relevant_tools,
                preconditions = excluded.preconditions,
                expected_effects = excluded.expected_effects,
                dormant = 0",
            params![
                skill.name,
                skill.description,
                skill.instructions,
                triggers,
                tools,
                source,
                skill.stats.usage_count,
                skill.stats.success_count,
                skill.stats.total_tokens,
                skill.contract.avg_tokens,
                skill.contract.pass_rate,
                preconditions,
                effects,
                skill.stats.last_used.map(|d| d.to_rfc3339()),
                skill.stats.created_at.to_rfc3339(),
            ],
        ).map_err(|e| format!("写入失败: {}", e))?;

        Ok(())
    }

    /// List all active skills (for /skills display)
    pub fn list_skills(&self) -> Vec<(String, String, u32, f64, u32)> {
        let mut stmt = match self.db
            .prepare("SELECT name, description, usage_count, pass_rate, avg_tokens FROM skills WHERE dormant = 0 ORDER BY usage_count DESC")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let rows = match stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        }) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        rows.flatten().collect()
    }

    /// Get cost savings estimate
    pub fn savings_estimate(&self) -> (u64, f64) {
        // Total tokens saved = sum of (exploration_estimate - actual) for skill-matched traces
        let mut stmt = match self.db
            .prepare("SELECT SUM(avg_tokens * usage_count) as saved FROM skills WHERE dormant = 0 AND source = 'evolved'")
        {
            Ok(s) => s,
            Err(_) => return (0, 0.0),
        };

        let saved_tokens: u64 = stmt.query_row([], |row| {
            row.get::<_, Option<u64>>(0).map(|v| v.unwrap_or(0))
        }).unwrap_or(0);

        // Rough estimate: 1M tokens ≈ ¥5 for DeepSeek
        let saved_cny = (saved_tokens as f64) / 1_000_000.0 * 5.0;
        (saved_tokens, saved_cny)
    }
}

// ── Skill MD Parser ─────────────────────────────────────────


fn parse_skill_md(raw: &str, source: SkillSource) -> Option<Skill> {
    // Split on --- for YAML frontmatter
    let parts: Vec<&str> = raw.splitn(3, "---").collect();
    if parts.len() < 3 { return None; }

    let front: &str = parts[1];
    let content: &str = parts[2].trim();

    #[derive(serde::Deserialize)]
    struct Frontmatter {
        name: String,
        description: String,
        #[serde(default)]
        trigger_patterns: Vec<String>,
        #[serde(default)]
        relevant_tools: Vec<String>,
    }

    let fm: Frontmatter = serde_yaml::from_str(front).ok()?;

    Some(Skill {
        name: fm.name,
        description: fm.description,
        instructions: content.to_string(),
        trigger_patterns: fm.trigger_patterns,
        relevant_tools: fm.relevant_tools,
        source,
        stats: SkillStats {
            usage_count: 0,
            success_count: 0,
            total_tokens: 0,
            last_used: None,
            created_at: Utc::now(),
        },
        contract: SkillContract {
            preconditions: vec![],
            expected_effects: vec![],
            pass_rate: 0.0,
            avg_tokens: 0,
        },
    })
}
