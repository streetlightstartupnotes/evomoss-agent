// Evolution: 5 operations that mutate the skill bank based on accumulated traces.
// Materialize → Merge → Split → Refine → Dormant. Lives in its own file so
// memory.rs stays focused on the read/write paths.

use super::{skill_from_row, MemoryBank, SKILL_COLS};
use crate::types::*;
use chrono::Utc;
use rusqlite::params;

impl MemoryBank {
    /// Check all evolution triggers and execute if needed
    pub fn evolve(&mut self, config: &MemoryConfig) -> Result<Vec<String>, String> {
        let mut actions = Vec::new();

        if !config.evolution_enabled { return Ok(actions); }

        actions.extend(self.try_materialize(config.materialize_threshold)?);
        actions.extend(self.try_merge()?);
        actions.extend(self.try_split()?);
        actions.extend(self.try_refine(config.refine_consecutive_failures)?);
        actions.extend(self.try_dormant(config.dormant_days)?);

        Ok(actions)
    }

    fn try_materialize(&self, threshold: u32) -> Result<Vec<String>, String> {
        let mut stmt = self.db
            .prepare("SELECT tool_sequence, frequency, success_count, avg_tokens FROM patterns WHERE evolved_skill IS NULL AND frequency >= ?1")
            .map_err(|e| format!("查询失败: {}", e))?;

        let rows = stmt.query_map(params![threshold], |row| {
            let seq: String = row.get(0)?;
            let freq: u32 = row.get(1)?;
            let success: u32 = row.get(2)?;
            let avg_tok: u32 = row.get(3)?;
            Ok((seq, freq, success, avg_tok))
        }).map_err(|e| format!("查询失败: {}", e))?;

        let mut results = Vec::new();
        for row in rows.flatten() {
            let (seq, freq, success, avg_tok) = row;
            let success_rate = success as f64 / freq as f64;

            if success_rate < 0.6 { continue; }

            let tools: Vec<String> = seq.split("→").map(String::from).collect();
            let name = format!("evolved-{}", &seq.replace("→", "-"));

            let trigger_patterns = self.extract_triggers_for_sequence(&seq).unwrap_or_default();
            if trigger_patterns.is_empty() {
                continue;
            }

            let description = match trigger_patterns.first() {
                Some(sample) => format!("自动学会：像「{}」这类任务", sample),
                None => format!("自动学会的技能（工具序列: {}）", seq),
            };

            let skill = Skill {
                name: name.clone(),
                description,
                instructions: format!(
                    "这是从 {} 次类似任务中总结出来的技能。\n\
                     典型工具调用序列：{}\n\
                     历史成功率 {:.0}%，平均消耗 {} tokens。\n\n\
                     遇到类似任务时，优先按此序列尝试，先看数据再行动。",
                    freq, seq, success_rate * 100.0, avg_tok
                ),
                trigger_patterns,
                relevant_tools: tools,
                source: SkillSource::Evolved,
                stats: SkillStats {
                    usage_count: 0,
                    success_count: 0,
                    total_tokens: 0,
                    last_used: None,
                    created_at: Utc::now(),
                },
                contract: SkillContract {
                    preconditions: vec![],
                    expected_effects: vec![format!("任务成功完成（历史成功率 {:.0}%）", success_rate * 100.0)],
                    pass_rate: success_rate,
                    avg_tokens: avg_tok,
                },
            };

            self.upsert_skill(&skill)?;

            self.db.execute(
                "UPDATE patterns SET evolved_skill = ?1 WHERE tool_sequence = ?2",
                params![name, seq],
            ).map_err(|e| format!("更新失败: {}", e))?;

            results.push(format!("🌿 学会了新技能「{}」（从 {} 次经��中总结）", name, freq));
        }

        Ok(results)
    }

    /// Pull successful user inputs that used this exact tool sequence, extract
    /// keyword phrases for trigger_patterns. Keywords are n-grams (unigram+bigram)
    /// that appear in ≥2 distinct inputs.
    fn extract_triggers_for_sequence(&self, tool_sequence: &str) -> Result<Vec<String>, String> {
        let mut stmt = self.db.prepare(
            "SELECT user_input, steps FROM traces WHERE outcome = 'success' ORDER BY created_at DESC LIMIT 500"
        ).map_err(|e| format!("查询失败: {}", e))?;

        let matched: Vec<String> = stmt
            .query_map([], |row| {
                let ui: String = row.get(0)?;
                let steps_json: String = row.get(1)?;
                Ok((ui, steps_json))
            })
            .map_err(|e| format!("查询失败: {}", e))?
            .filter_map(|r| r.ok())
            .filter_map(|(ui, steps_json)| {
                let steps: Vec<TraceStep> = serde_json::from_str(&steps_json).ok()?;
                let seq: String = steps.iter()
                    .map(|s| s.tool_name.clone())
                    .collect::<Vec<_>>()
                    .join("→");
                if seq == tool_sequence { Some(ui) } else { None }
            })
            .collect();

        if matched.len() < 2 {
            return Ok(Vec::new());
        }

        use std::collections::HashMap;
        let mut counts: HashMap<String, u32> = HashMap::new();
        let stop_chars = ['的', '了', '是', '在', '我', '你', '吗', '呢', '啊', '哈', '帮', '下'];

        for input in &matched {
            let cleaned: String = input.chars()
                .filter(|c| !c.is_ascii_punctuation() && !"，。！？、；：".contains(*c))
                .collect();
            let tokens: Vec<String> = cleaned
                .split_whitespace()
                .flat_map(|w| chunk_by_script(w))
                .filter(|t| {
                    let char_count = t.chars().count();
                    char_count >= 2
                        && char_count <= 12
                        && !t.chars().all(|c| stop_chars.contains(&c))
                })
                .collect();

            let unique: std::collections::HashSet<String> = tokens.into_iter().collect();
            for t in unique {
                *counts.entry(t).or_insert(0) += 1;
            }
        }

        let min_support = 2u32.max((matched.len() as u32) / 3);
        let mut triggers: Vec<(String, u32)> = counts
            .into_iter()
            .filter(|(_, c)| *c >= min_support)
            .collect();
        triggers.sort_by(|a, b| b.1.cmp(&a.1));

        Ok(triggers.into_iter().take(8).map(|(k, _)| k).collect())
    }

    fn try_refine(&self, _consecutive_failures: u32) -> Result<Vec<String>, String> {
        let mut stmt = self.db
            .prepare("SELECT name, pass_rate, usage_count FROM skills WHERE dormant = 0 AND pass_rate < 0.5 AND usage_count >= 5")
            .map_err(|e| format!("查询失败: {}", e))?;

        let candidates: Vec<(String, f64, u32)> = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, u32>(2)?))
        }).map_err(|e| format!("查询失败: {}", e))?
          .filter_map(|r| r.ok())
          .collect();

        let mut results = Vec::new();
        for (name, rate, count) in candidates {
            let mut s2 = self.db.prepare(
                "SELECT outcome FROM traces WHERE matched_skill = ?1 ORDER BY created_at DESC LIMIT 20"
            ).map_err(|e| format!("查询失败: {}", e))?;
            let outcomes: Vec<String> = s2
                .query_map(params![name], |row| row.get::<_, String>(0))
                .map_err(|e| format!("查询失败: {}", e))?
                .filter_map(|r| r.ok())
                .collect();

            if outcomes.is_empty() { continue; }
            let recent_success = outcomes.iter().filter(|o| o.as_str() == "success").count();
            let recent_rate = recent_success as f64 / outcomes.len() as f64;

            if recent_rate < 0.3 {
                self.db.execute(
                    "UPDATE skills SET dormant = 1 WHERE name = ?1",
                    params![name],
                ).map_err(|e| format!("更新失败: {}", e))?;
                results.push(format!("🛠 技能「{}」近 {} 次成功率 {:.0}%，已休眠等待重学", name, outcomes.len(), recent_rate * 100.0));
            } else {
                self.db.execute(
                    "UPDATE skills SET pass_rate = ?1 WHERE name = ?2",
                    params![recent_rate, name],
                ).map_err(|e| format!("更新失败: {}", e))?;
                results.push(format!("⚠️ 技能「{}」整体成功率 {:.0}%（最近 {:.0}%，用了 {} 次），已更新评分", name, rate * 100.0, recent_rate * 100.0, count));
            }
        }
        Ok(results)
    }

    /// Surface skills whose recent pass rate is in the "refine zone": not bad
    /// enough to dormant, not good enough to keep as-is. Returns (skill, recent
    /// failure traces) tuples so the caller can LLM-rewrite instructions.
    pub fn refine_candidates(&self) -> Result<Vec<(Skill, Vec<Trace>)>, String> {
        let mut stmt = self.db.prepare(
            "SELECT name FROM skills WHERE dormant = 0 AND usage_count >= 5 AND pass_rate >= 0.3 AND pass_rate < 0.6"
        ).map_err(|e| format!("查询失败: {}", e))?;

        let names: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("查询失败: {}", e))?
            .filter_map(|r| r.ok())
            .collect();

        let mut out = Vec::new();
        for name in names {
            let skill = match self.find_skill(&name) {
                Some(s) => s,
                None => continue,
            };

            let mut s2 = self.db.prepare(
                "SELECT id, session_id, user_input, matched_skill, steps, outcome, tokens_total, duration_ms, created_at \
                 FROM traces WHERE matched_skill = ?1 AND outcome != 'success' ORDER BY created_at DESC LIMIT 5"
            ).map_err(|e| format!("查询失败: {}", e))?;

            let traces: Vec<Trace> = s2
                .query_map(params![name], |row| {
                    let steps_json: String = row.get(4)?;
                    let outcome_str: String = row.get(5)?;
                    let created_str: String = row.get(8)?;
                    Ok(Trace {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        user_input: row.get(2)?,
                        matched_skill: row.get(3)?,
                        steps: serde_json::from_str(&steps_json).unwrap_or_default(),
                        outcome: match outcome_str.as_str() {
                            "success" => Outcome::Success,
                            "partial" => Outcome::Partial,
                            _ => Outcome::Failed,
                        },
                        tokens_total: row.get(6)?,
                        duration_ms: row.get(7)?,
                        created_at: created_str.parse().unwrap_or_else(|_| Utc::now()),
                    })
                })
                .map_err(|e| format!("查询失败: {}", e))?
                .filter_map(|r| r.ok())
                .collect();

            if traces.is_empty() { continue; }
            out.push((skill, traces));
        }
        Ok(out)
    }

    /// Replace the instructions of a skill (after LLM-rewrite). Also resets
    /// pass_rate to a neutral 0.5 so historical failures don't keep dragging
    /// the skill back into the refine band — new traces decide the fate.
    pub fn update_skill_instructions(&self, name: &str, new_instructions: &str) -> Result<(), String> {
        self.db.execute(
            "UPDATE skills SET instructions = ?1, pass_rate = 0.5, success_count = 0, usage_count = 0 WHERE name = ?2",
            params![new_instructions, name],
        ).map_err(|e| format!("更新失败: {}", e))?;
        Ok(())
    }

    fn try_dormant(&self, days: u32) -> Result<Vec<String>, String> {
        let cutoff = Utc::now() - chrono::Duration::days(days as i64);
        let cutoff_str = cutoff.to_rfc3339();

        self.db.execute(
            "UPDATE skills SET dormant = 1 WHERE dormant = 0 AND last_used IS NOT NULL AND last_used < ?1",
            params![cutoff_str],
        ).map_err(|e| format!("更新失败: {}", e))?;

        let changed = self.db.changes();
        let mut results = Vec::new();
        if changed > 0 {
            results.push(format!("💤 {} 个长期未用的技能已休眠", changed));
        }
        Ok(results)
    }

    /// Merge: two skills with >80% tool overlap AND trigger intersection → combine
    fn try_merge(&self) -> Result<Vec<String>, String> {
        let sql = format!("SELECT {} FROM skills WHERE dormant = 0", SKILL_COLS);
        let mut stmt = self.db.prepare(&sql)
            .map_err(|e| format!("查询失败: {}", e))?;

        let rows: Vec<Skill> = stmt.query_map([], skill_from_row)
            .map_err(|e| format!("查询失败: {}", e))?
            .filter_map(|r| r.ok())
            .collect();

        let mut results = Vec::new();
        let mut merged_names: std::collections::HashSet<String> = std::collections::HashSet::new();

        for i in 0..rows.len() {
            if merged_names.contains(&rows[i].name) { continue; }
            for j in (i + 1)..rows.len() {
                if merged_names.contains(&rows[j].name) { continue; }

                let a = &rows[i];
                let b = &rows[j];

                let overlap_count = a.relevant_tools.iter()
                    .filter(|t| b.relevant_tools.contains(t))
                    .count();
                let union_count = a.relevant_tools.iter()
                    .chain(b.relevant_tools.iter())
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let tool_overlap = if union_count > 0 {
                    overlap_count as f64 / union_count as f64
                } else { 0.0 };

                let trigger_intersect = a.trigger_patterns.iter()
                    .any(|t| b.trigger_patterns.iter().any(|bt| t.to_lowercase() == bt.to_lowercase()));

                if tool_overlap > 0.8 && trigger_intersect {
                    let merged_name = if a.stats.usage_count >= b.stats.usage_count {
                        a.name.clone()
                    } else {
                        b.name.clone()
                    };
                    let absorbed = if merged_name == a.name { &b.name } else { &a.name };

                    let combined_triggers: Vec<String> = a.trigger_patterns.iter()
                        .chain(b.trigger_patterns.iter())
                        .cloned()
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect();

                    let combined_tools: Vec<String> = a.relevant_tools.iter()
                        .chain(b.relevant_tools.iter())
                        .cloned()
                        .collect::<std::collections::HashSet<_>>()
                        .into_iter()
                        .collect();

                    let total_usage = a.stats.usage_count + b.stats.usage_count;
                    let total_success = a.stats.success_count + b.stats.success_count;
                    let merged_pass_rate = if total_usage > 0 {
                        total_success as f64 / total_usage as f64
                    } else { 0.5 };

                    let merged = Skill {
                        name: merged_name.clone(),
                        description: if a.description == b.description {
                            a.description.clone()
                        } else {
                            format!("{} / {}", a.description, b.description)
                        },
                        instructions: merge_instructions(&a.instructions, &b.instructions),
                        trigger_patterns: combined_triggers,
                        relevant_tools: combined_tools,
                        source: SkillSource::Evolved,
                        stats: SkillStats {
                            usage_count: total_usage,
                            success_count: total_success,
                            total_tokens: a.stats.total_tokens + b.stats.total_tokens,
                            last_used: std::cmp::max(a.stats.last_used, b.stats.last_used),
                            created_at: std::cmp::min(a.stats.created_at, b.stats.created_at),
                        },
                        contract: SkillContract {
                            preconditions: a.contract.preconditions.iter()
                                .chain(b.contract.preconditions.iter())
                                .cloned()
                                .collect::<std::collections::HashSet<_>>()
                                .into_iter()
                                .collect(),
                            expected_effects: a.contract.expected_effects.iter()
                                .chain(b.contract.expected_effects.iter())
                                .cloned()
                                .collect::<std::collections::HashSet<_>>()
                                .into_iter()
                                .collect(),
                            pass_rate: merged_pass_rate,
                            avg_tokens: (a.contract.avg_tokens + b.contract.avg_tokens) / 2,
                        },
                    };

                    self.upsert_skill(&merged)?;
                    self.db.execute(
                        "UPDATE skills SET dormant = 1 WHERE name = ?1",
                        params![absorbed],
                    ).map_err(|e| format!("更新失败: {}", e))?;

                    merged_names.insert(absorbed.clone());
                    results.push(format!("🔗 合并了「{}」和「{}」→「{}」", a.name, b.name, merged_name));
                }
            }
        }

        Ok(results)
    }

    /// Split: skills with >5 diverse triggers spanning different tool groups → split
    fn try_split(&self) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT {} FROM skills WHERE dormant = 0 AND source = 'evolved'",
            SKILL_COLS
        );
        let mut stmt = self.db.prepare(&sql)
            .map_err(|e| format!("查询失败: {}", e))?;

        let rows: Vec<Skill> = stmt.query_map([], skill_from_row)
            .map_err(|e| format!("查询失��: {}", e))?
            .filter_map(|r| r.ok())
            .collect();

        let mut results = Vec::new();

        for skill in &rows {
            if skill.trigger_patterns.len() <= 5 || skill.relevant_tools.len() <= 3 {
                continue;
            }

            let file_triggers: Vec<&String> = skill.trigger_patterns.iter()
                .filter(|t| {
                    let t = t.to_lowercase();
                    t.contains("文件") || t.contains("file") || t.contains("读取") || t.contains("写入") || t.contains("编辑")
                })
                .collect();
            let terminal_triggers: Vec<&String> = skill.trigger_patterns.iter()
                .filter(|t| {
                    let t = t.to_lowercase();
                    t.contains("命令") || t.contains("执行") || t.contains("终端") || t.contains("command") || t.contains("shell")
                })
                .collect();
            let web_triggers: Vec<&String> = skill.trigger_patterns.iter()
                .filter(|t| {
                    let t = t.to_lowercase();
                    t.contains("搜索") || t.contains("网页") || t.contains("web") || t.contains("url") || t.contains("联网")
                })
                .collect();

            let groups: Vec<(&str, Vec<&String>, Vec<String>)> = vec![
                ("file", file_triggers, vec!["file_read", "file_write", "file_edit", "glob", "grep"].into_iter().map(String::from).collect()),
                ("terminal", terminal_triggers, vec!["terminal"].into_iter().map(String::from).collect()),
                ("web", web_triggers, vec!["web_search", "web_fetch"].into_iter().map(String::from).collect()),
            ].into_iter()
             .filter(|(_, triggers, _)| triggers.len() >= 2)
             .collect();

            if groups.len() < 2 { continue; }

            self.db.execute(
                "UPDATE skills SET dormant = 1 WHERE name = ?1",
                params![skill.name],
            ).map_err(|e| format!("更新失败: {}", e))?;

            for (group_name, triggers, tools) in &groups {
                let new_name = format!("{}-{}", skill.name, group_name);
                let trigger_strs: Vec<String> = triggers.iter().map(|t| (*t).clone()).collect();
                let tool_strs: Vec<String> = tools.to_vec();

                let split_skill = Skill {
                    name: new_name.clone(),
                    description: format!("{}（{}类）", skill.description, group_name),
                    instructions: skill.instructions.clone(),
                    trigger_patterns: trigger_strs,
                    relevant_tools: tool_strs,
                    source: SkillSource::Evolved,
                    stats: SkillStats {
                        usage_count: skill.stats.usage_count / groups.len() as u32,
                        success_count: skill.stats.success_count / groups.len() as u32,
                        total_tokens: skill.stats.total_tokens / groups.len() as u64,
                        last_used: skill.stats.last_used,
                        created_at: Utc::now(),
                    },
                    contract: SkillContract {
                        preconditions: skill.contract.preconditions.clone(),
                        expected_effects: skill.contract.expected_effects.clone(),
                        pass_rate: skill.contract.pass_rate,
                        avg_tokens: skill.contract.avg_tokens,
                    },
                };

                self.upsert_skill(&split_skill)?;
                self.db.execute(
                    "UPDATE skills SET dormant = 0 WHERE name = ?1",
                    params![new_name],
                ).map_err(|e| format!("激活失败: {}", e))?;
            }

            results.push(format!("✂️ 拆分了「{}」→ {} 个专精技能", skill.name, groups.len()));
        }

        Ok(results)
    }
}

// ── Helpers ─────────────────────────────────────────────────

/// Pick the longer/higher-signal body as base, then append only lines from the
/// other that are not substrings of the base. Keeps token cost from ballooning
/// when skills are merged repeatedly.
fn merge_instructions(a: &str, b: &str) -> String {
    let (base, extra) = if a.chars().count() >= b.chars().count() { (a, b) } else { (b, a) };
    let base_lower = base.to_lowercase();
    let mut added: Vec<String> = Vec::new();
    for line in extra.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        if trimmed.chars().count() < 4 { continue; }
        if base_lower.contains(&trimmed.to_lowercase()) { continue; }
        added.push(trimmed.to_string());
    }
    if added.is_empty() {
        base.to_string()
    } else {
        format!("{}\n\n补充要点:\n- {}", base, added.join("\n- "))
    }
}

/// Split a whitespace-less token by script boundary (Han / ASCII / digit)
/// and emit 2/3-grams for CJK chunks so phrases can be detected.
fn chunk_by_script(s: &str) -> Vec<String> {
    if s.is_empty() { return Vec::new(); }
    let mut out: Vec<String> = Vec::new();
    let mut current: String = String::new();
    let mut last_kind: Option<u8> = None;

    let kind_of = |c: char| -> u8 {
        if c.is_ascii_alphabetic() { 1 }
        else if c.is_ascii_digit() { 2 }
        else if (c as u32) >= 0x4E00 && (c as u32) <= 0x9FFF { 3 }
        else { 0 }
    };

    for c in s.chars() {
        let k = kind_of(c);
        if k == 0 { continue; }
        match last_kind {
            Some(prev) if prev != k => {
                if !current.is_empty() { out.push(current.clone()); }
                current.clear();
            }
            _ => {}
        }
        current.push(c);
        last_kind = Some(k);
    }
    if !current.is_empty() { out.push(current); }

    let mut extra: Vec<String> = Vec::new();
    for chunk in &out {
        let chars: Vec<char> = chunk.chars().collect();
        if chars.len() >= 3 && chars.iter().all(|c| (*c as u32) >= 0x4E00 && (*c as u32) <= 0x9FFF) {
            for n in 2..=3 {
                if chars.len() < n { continue; }
                for i in 0..=chars.len() - n {
                    let gram: String = chars[i..i + n].iter().collect();
                    extra.push(gram);
                }
            }
        }
    }
    out.extend(extra);
    out
}
