// Agent core loop — retrieve memory, execute, record, evolve.
// 5 token-saving embedding points baked in.

use crate::llm::LlmClient;
use crate::memory::MemoryBank;
use crate::store::SessionStore;
use crate::tools::ToolRegistry;
use crate::types::*;
use chrono::Utc;
use std::time::Instant;

pub struct Agent {
    llm: LlmClient,
    memory: MemoryBank,
    tools: ToolRegistry,
    sessions: SessionStore,
    session_id: String,
    memory_config: MemoryConfig,
    /// Compressed history summary (token saving embedding point 2)
    history_summary: String,
    /// Sliding window of recent messages
    recent_messages: Vec<ChatMessage>,
    /// Max messages in sliding window
    window_size: usize,
    /// Running token counter for this session
    session_tokens: u64,
    /// Suppress stdout streaming (web server mode)
    silent: bool,
    /// Turn counter (used to rate-limit LLM-driven refine + evolve)
    turn_count: u32,
}

impl Agent {
    pub fn new(
        llm: LlmClient,
        memory: MemoryBank,
        tools: ToolRegistry,
        sessions: SessionStore,
        session_id: String,
        memory_config: MemoryConfig,
    ) -> Self {
        Self {
            llm,
            memory,
            tools,
            sessions,
            session_id,
            memory_config,
            history_summary: String::new(),
            recent_messages: Vec::new(),
            window_size: 20,
            session_tokens: 0,
            silent: false,
            turn_count: 0,
        }
    }

    /// Hot-swap the LLM client (e.g. after the user changes provider in the UI).
    pub fn reload_model(&mut self, cfg: ModelConfig) {
        self.llm = LlmClient::new(cfg);
    }

    /// Set silent mode (suppress stdout streaming for web server)
    pub fn set_silent(&mut self, silent: bool) {
        self.silent = silent;
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Load persisted messages for a session (for UI history display).
    /// Returns (role, content) pairs — the UI doesn't render tool turns.
    pub fn session_messages(&self, id: &str) -> Vec<(String, String)> {
        self.sessions
            .load_messages(id)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| matches!(m.role, Role::User | Role::Assistant) && !m.content.is_empty())
            .map(|m| {
                let role = match m.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    _ => "other",
                };
                (role.into(), m.content)
            })
            .collect()
    }

    /// Create a new session and switch to it
    pub fn new_session(&mut self, name: &str, working_dir: &str) -> Result<String, String> {
        let session = self.sessions.create(name, working_dir, &self.llm.model_name().to_string())?;
        self.session_id = session.id.clone();
        self.recent_messages.clear();
        self.history_summary.clear();
        self.session_tokens = 0;
        Ok(session.id)
    }

    /// Switch to an existing session
    pub fn switch_session(&mut self, id: &str) -> Result<(), String> {
        let _session = self.sessions.get(id)?.ok_or("对话不存在")?;
        // Load existing messages into window, preserving tool_calls and tool_call_id
        let messages = self.sessions.load_messages(id)?;
        self.recent_messages = messages.into_iter().map(|m| ChatMessage {
            role: m.role,
            content: m.content,
            tool_calls: m.tool_calls,
            tool_call_id: m.tool_call_id,
        }).collect();
        self.session_id = id.to_string();
        self.history_summary.clear();
        self.session_tokens = 0;
        Ok(())
    }

    /// List sessions for display
    pub fn list_sessions(&self) -> Vec<(String, String, bool, u32)> {
        self.sessions.list()
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id, s.name, s.pinned, s.message_count))
            .collect()
    }

    /// Toggle pin for a session
    pub fn toggle_pin(&self, id: &str) -> Result<bool, String> {
        self.sessions.toggle_pin(id)
    }

    /// Rename a session
    pub fn rename_session(&self, id: &str, name: &str) -> Result<(), String> {
        self.sessions.rename(id, name)
    }

    /// Main entry point — process a user message, return response
    pub async fn chat(&mut self, user_input: &str) -> String {
        let start = Instant::now();
        self.turn_count = self.turn_count.wrapping_add(1);

        // ── Natural language command detection ─────────────
        if let Some(response) = self.handle_natural_command(user_input) {
            return response;
        }

        // ── Embedding Point 1: Route via MemoryBank ────────
        let (system_prompt, filtered_tools, matched_skill) = self.route(user_input);

        // ── Embedding Point 2: Build compact context ───────
        let persist_start = self.recent_messages.len();
        self.recent_messages.push(ChatMessage {
            role: Role::User,
            content: user_input.into(),
            tool_calls: None,
            tool_call_id: None,
        });

        // ── Agent loop (with early stop) ───────────────────
        let mut trace_steps: Vec<TraceStep> = Vec::new();
        let (final_response, total_tokens) =
            self.run_loop(&system_prompt, &filtered_tools, &mut trace_steps).await;

        if !self.silent { println!(); }

        // ── Record trace + persist messages ────────────────
        let outcome = derive_outcome(&trace_steps);
        self.record_turn(user_input, matched_skill.as_deref(), trace_steps, outcome, total_tokens, start);
        self.persist_turn(persist_start, total_tokens);

        // ── Background-ish maintenance ─────────────────────
        if self.recent_messages.len() > self.window_size * 2 {
            self.compress_history().await;
        }
        if self.turn_count % 10 == 0 {
            let _ = self.try_llm_refine().await;
        }

        self.format_with_footer(&final_response, total_tokens)
    }

    /// Pick system prompt + tool subset based on memory routing.
    fn route(&self, user_input: &str) -> (String, Vec<ToolDef>, Option<String>) {
        match self.memory.retrieve(user_input) {
            Some((skill, confidence)) if confidence > 0.4 => {
                let prompt = format!(
                    "你是一个 AI 助手。以下是你已学会的技能指令：\n\n{}\n\n\
                     请严格按照技能指令执行。如果任务超出这个技能范围，用你自己的判断处理。",
                    skill.instructions
                );
                let tools = self.memory.filtered_tools_for(&skill, &self.tools.all_defs());
                let name = skill.name.clone();
                (prompt, tools, Some(name))
            }
            _ => {
                let prompt = "你是一个 AI 助手，帮助用户完成各种任务。\
                              你可以使用工具来执行操作。遇到不确定的情况，先问用户。".into();
                (prompt, self.tools.all_defs(), None)
            }
        }
    }

    /// LLM ↔ tool-call loop. Mutates `recent_messages` with assistant + tool messages.
    /// Returns (final assistant text, total tokens used).
    async fn run_loop(
        &mut self,
        system_prompt: &str,
        filtered_tools: &[ToolDef],
        trace_steps: &mut Vec<TraceStep>,
    ) -> (String, u32) {
        let silent = self.silent;
        let mut iterations = 0;
        let max_iterations = 50;
        let mut final_response = String::new();
        let mut total_tokens: u32 = 0;

        loop {
            if iterations >= max_iterations { break; }
            iterations += 1;

            let context = self.build_context(system_prompt);

            let response = self.llm
                .chat_stream(
                    &context.system,
                    &context.messages,
                    filtered_tools,
                    &|token: &str| {
                        if !silent {
                            print!("{}", token);
                            use std::io::Write;
                            let _ = std::io::stdout().flush();
                        }
                    },
                )
                .await;

            let response = match response {
                Ok(r) => r,
                Err(e) => {
                    final_response = format!("出错了: {}", e);
                    break;
                }
            };

            total_tokens += response.usage.total_tokens;
            self.session_tokens += response.usage.total_tokens as u64;

            if response.tool_calls.is_empty() {
                if let Some(text) = &response.content {
                    final_response = text.clone();
                    self.recent_messages.push(ChatMessage {
                        role: Role::Assistant,
                        content: text.clone(),
                        tool_calls: None,
                        tool_call_id: None,
                    });
                }
                break; // Embedding Point 5: early stop
            }

            // Process tool calls
            let mut tool_results: Vec<ChatMessage> = Vec::new();
            let per_call_tokens = response.usage.total_tokens / response.tool_calls.len().max(1) as u32;
            for tc in &response.tool_calls {
                let result = match tc.name.as_str() {
                    "ask_user" => self.handle_ask_user(&tc.arguments),
                    "invoke_skill" => self.handle_invoke_skill(&tc.arguments),
                    _ => self.tools.execute(&tc.name, &tc.arguments).await,
                };

                let distilled = self.distill_output(&result.output);

                trace_steps.push(TraceStep {
                    tool_name: tc.name.clone(),
                    arguments_summary: truncate(&tc.arguments, 100).to_string(),
                    result_summary: distilled.clone(),
                    success: result.success,
                    tokens_used: per_call_tokens,
                });

                tool_results.push(ChatMessage {
                    role: Role::Tool,
                    content: distilled,
                    tool_calls: None,
                    tool_call_id: Some(tc.id.clone()),
                });
            }

            self.recent_messages.push(ChatMessage {
                role: Role::Assistant,
                content: response.content.clone().unwrap_or_default(),
                tool_calls: Some(response.tool_calls.clone()),
                tool_call_id: None,
            });
            self.recent_messages.extend(tool_results);
        }

        (final_response, total_tokens)
    }

    /// Write the trace + bump skill stats. Best-effort (errors swallowed).
    fn record_turn(
        &self,
        user_input: &str,
        matched_skill: Option<&str>,
        trace_steps: Vec<TraceStep>,
        outcome: Outcome,
        total_tokens: u32,
        start: Instant,
    ) {
        let trace = Trace {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            user_input: user_input.into(),
            matched_skill: matched_skill.map(String::from),
            steps: trace_steps,
            outcome,
            tokens_total: total_tokens,
            duration_ms: start.elapsed().as_millis() as u64,
            created_at: Utc::now(),
        };
        let _ = self.memory.record_trace(&trace);

        if let Some(name) = matched_skill {
            let _ = self.memory.update_skill_stats(name, total_tokens, outcome == Outcome::Success);
        }
    }

    /// Append every new message in this turn to the on-disk session.
    fn persist_turn(&self, persist_start: usize, total_tokens: u32) {
        let new_msgs = &self.recent_messages[persist_start..];
        let len = new_msgs.len().max(1) as u32;
        for (idx, cm) in new_msgs.iter().enumerate() {
            let tokens_for_msg = if idx == 0 { 0 } else { total_tokens / len };
            let msg = Message {
                role: cm.role.clone(),
                content: cm.content.clone(),
                tool_calls: cm.tool_calls.clone(),
                tool_call_id: cm.tool_call_id.clone(),
                tokens: tokens_for_msg,
            };
            let _ = self.sessions.append_message(&self.session_id, &msg);
        }
    }

    fn format_with_footer(&self, body: &str, total_tokens: u32) -> String {
        if total_tokens == 0 {
            body.to_string()
        } else {
            let cost = self.estimate_cost(total_tokens);
            format!("{}\n（{} tok · ¥{:.3}）", body, total_tokens, cost)
        }
    }

    /// Try to trigger evolution. Self-rate-limited (every 5 turns) so callers
    /// don't have to remember to throttle. Errors are swallowed.
    pub fn try_evolve(&mut self) -> Vec<String> {
        if self.turn_count == 0 || self.turn_count % 5 != 0 {
            return Vec::new();
        }
        let cfg = self.memory_config.clone();
        self.memory.evolve(&cfg).unwrap_or_default()
    }

    /// LLM-driven refine: pick skills stuck in the "mediocre" band and rewrite
    /// their instructions based on recent failure traces. Best-effort; errors
    /// are swallowed so this never breaks the chat turn. Rate-limited by the
    /// caller (e.g. only run every N turns).
    pub async fn try_llm_refine(&mut self) -> Vec<String> {
        let candidates = match self.memory.refine_candidates() {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut msgs = Vec::new();

        // Cap at 2 per run so we don't spam the light model.
        for (skill, failure_traces) in candidates.into_iter().take(2) {
            let failures_summary: String = failure_traces.iter()
                .take(5)
                .map(|t| {
                    let tools: Vec<String> = t.steps.iter()
                        .map(|s| format!("{}{}", s.tool_name, if s.success { "✓" } else { "✗" }))
                        .collect();
                    format!("- 用户说: {}\n  工具轨迹: {}", truncate(&t.user_input, 120), tools.join("→"))
                })
                .collect::<Vec<_>>()
                .join("\n");

            let prompt = format!(
                "以下技能最近表现不佳，请基于失败案例改写它的执行指令（instructions），\
                 让它下次更容易成功。只输出新的 instructions 正文，不要前言、不要代码块、不要标题。\n\n\
                 技能名: {}\n\
                 描述: {}\n\
                 当前成功率: {:.0}%\n\n\
                 当前 instructions:\n{}\n\n\
                 最近失败案例:\n{}\n\n\
                 改写要求：\n\
                 1. 保留原指令中仍然正确的部分\n\
                 2. 针对失败原因补充检查步骤或边界条件\n\
                 3. 总长度不超过 400 字",
                skill.name,
                skill.description,
                skill.contract.pass_rate * 100.0,
                truncate(&skill.instructions, 800),
                failures_summary,
            );

            let reply = self.llm.chat_light(
                "你是一个技能指令优化助手。基于失败案例改写 instructions，使其更具体、更可执行。",
                &[ChatMessage { role: Role::User, content: prompt, tool_calls: None, tool_call_id: None }],
            ).await;

            if let Ok(resp) = reply {
                if let Some(new_instr) = resp.content {
                    let new_instr = new_instr.trim();
                    if new_instr.len() > 40 && new_instr != skill.instructions {
                        if self.memory.update_skill_instructions(&skill.name, new_instr).is_ok() {
                            msgs.push(format!("🔧 根据近期失败经验改写了技能「{}」的指令", skill.name));
                        }
                    }
                }
            }
        }
        msgs
    }
}

// ── Context Building (Embedding Point 2) ────────────────────

struct Context {
    system: String,
    messages: Vec<ChatMessage>,
}

impl Agent {
    fn build_context(&self, system_prompt: &str) -> Context {
        let mut system = system_prompt.to_string();

        // Add compressed summary if exists
        if !self.history_summary.is_empty() {
            system.push_str(&format!(
                "\n\n之前的对话摘要：{}", self.history_summary
            ));
        }

        // Sliding window: last N messages, but aligned so we never start in the
        // middle of an Assistant(tool_calls) → Tool(result) pair. Otherwise
        // APIs (especially Anthropic) reject unmatched tool_use/tool_result.
        let total = self.recent_messages.len();
        let mut start = total.saturating_sub(self.window_size);
        while start < total {
            let msg = &self.recent_messages[start];
            let is_orphan_tool = msg.role == Role::Tool;
            let is_assistant_with_tools = msg.role == Role::Assistant
                && msg.tool_calls.as_ref().map(|t| !t.is_empty()).unwrap_or(false);
            // A Tool message right at the boundary means its Assistant parent is outside → skip.
            // An Assistant-with-tools at the boundary is fine only if its Tool children are inside.
            if is_orphan_tool {
                start += 1;
                continue;
            }
            if is_assistant_with_tools {
                // Ensure the following messages include matching Tool results.
                // If window is tight, skip to next User message boundary.
                let has_following_tool = self.recent_messages[start + 1..]
                    .iter()
                    .any(|m| m.role == Role::Tool);
                if !has_following_tool {
                    start += 1;
                    continue;
                }
            }
            break;
        }
        // Prefer starting at a User message if possible (cleaner boundary)
        let mut aligned = start;
        while aligned < total && self.recent_messages[aligned].role != Role::User {
            aligned += 1;
        }
        if aligned < total {
            start = aligned;
        }
        let messages: Vec<ChatMessage> = self.recent_messages[start..].to_vec();

        Context { system, messages }
    }
}

// ── Tool Output Distillation (Embedding Point 3) ────────────

impl Agent {
    /// Handle ask_user tool: in CLI (non-silent) read stdin; in server-mode
    /// return a marker so LLM proceeds without blocking.
    fn handle_ask_user(&self, args: &str) -> ToolResult {
        let v: serde_json::Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return ToolResult { output: format!("参数错误: {}", e), success: false },
        };
        let question = v["question"].as_str().unwrap_or("").to_string();

        if self.silent {
            // Server / scheduled mode — cannot prompt user synchronously.
            return ToolResult {
                output: format!(
                    "（当前模式无法实时与用户交互）问题已记录: {}。请基于现有信息做最佳判断后继续。",
                    question
                ),
                success: true,
            };
        }

        // CLI: prompt user synchronously
        use std::io::{self, Write};
        println!();
        print!("  ❓ {}\n  > ", question);
        let _ = io::stdout().flush();
        let mut input = String::new();
        match io::stdin().read_line(&mut input) {
            Ok(_) => {
                let answer = input.trim();
                if answer.is_empty() {
                    ToolResult { output: "（用户未回应，请基于现有信息继续）".into(), success: true }
                } else {
                    ToolResult { output: format!("用户回答: {}", answer), success: true }
                }
            }
            Err(e) => ToolResult { output: format!("读取输入失败: {}", e), success: false },
        }
    }

    /// Handle invoke_skill: look up the skill, return its instructions so
    /// the LLM follows them in the next iteration.
    fn handle_invoke_skill(&self, args: &str) -> ToolResult {
        let v: serde_json::Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return ToolResult { output: format!("参数错误: {}", e), success: false },
        };
        let name = v["skill_name"].as_str().unwrap_or("").to_string();
        let extra_args = v.get("args").and_then(|a| a.as_str()).unwrap_or("");

        match self.memory.find_skill(&name) {
            Some(skill) => {
                let header = format!(
                    "已激活技能「{}」（{}）。请严格按以下指令执行：",
                    skill.name, skill.description
                );
                let extra = if extra_args.is_empty() {
                    String::new()
                } else {
                    format!("\n\n附加参数: {}", extra_args)
                };
                ToolResult {
                    output: format!("{}\n\n--- 技能指令 ---\n{}{}", header, skill.instructions, extra),
                    success: true,
                }
            }
            None => ToolResult {
                output: format!("找不到技能「{}」。可用技能见 /skills。", name),
                success: false,
            },
        }
    }

    /// Distill tool output to essential info (≤100 chars target)
    fn distill_output(&self, output: &str) -> String {
        // Rule-based distillation (zero token cost)
        let trimmed = output.trim();

        // If already short, keep as-is
        if trimmed.len() <= 200 { return trimmed.to_string(); }

        // For terminal output: extract last few meaningful lines
        let lines: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();

        // Try to find key indicators
        let mut summary_parts: Vec<String> = Vec::new();

        for line in lines.iter().rev().take(5) {
            let l = line.trim();
            if l.contains("error") || l.contains("Error") || l.contains("FAIL") {
                summary_parts.push(format!("❌ {}", truncate(l, 60)));
            } else if l.contains("success") || l.contains("Success") || l.contains("PASS") {
                summary_parts.push(format!("✓ {}", truncate(l, 60)));
            } else if l.contains("modified") || l.contains("created") || l.contains("deleted") {
                summary_parts.push(truncate(l, 60).to_string());
            }
        }

        if !summary_parts.is_empty() {
            return summary_parts.join("; ");
        }

        // Fallback: first line + last line + truncation notice
        let first = lines.first().map(|l| truncate(l, 80)).unwrap_or_default();
        let last = lines.last().map(|l| truncate(l, 80)).unwrap_or_default();
        format!("{} ... {} (共 {} 行，已精简)", first, last, lines.len())
    }

    async fn compress_history(&mut self) {
        // Build history text from the to-be-compressed slice WITHOUT draining first.
        // Only drain on success — otherwise we'd silently lose context if the LLM call fails.
        let cutoff = self.recent_messages.len().saturating_sub(self.window_size);
        if cutoff == 0 { return; }

        let history_text: String = self.recent_messages[..cutoff]
            .iter()
            .map(|msg| {
                let role_label = match msg.role {
                    Role::User => "用户",
                    Role::Assistant => "助手",
                    Role::System => "系统",
                    Role::Tool => "工具结果",
                };

                let tool_calls_summary = msg.tool_calls.as_ref()
                    .filter(|tcs| !tcs.is_empty())
                    .map(|tcs| {
                        let names: Vec<String> = tcs.iter()
                            .map(|tc| {
                                let args_preview = truncate(&tc.arguments, 80);
                                format!("{}({})", tc.name, args_preview)
                            })
                            .collect();
                        format!(" [调用工具: {}]", names.join(", "))
                    })
                    .unwrap_or_default();

                format!("{}: {}{}", role_label, truncate(&msg.content, 200), tool_calls_summary)
            })
            .collect::<Vec<_>>()
            .join("\n");

        let prompt = format!(
            "用1-2句话总结以下对话的关键信息（包括重要决策、文件路径、错误信息、调用过哪些工具）：\n\n{}",
            history_text
        );

        let summary = match self.llm.chat_light(
            "你是一个对话摘要助手。用中文输出，简洁精确。",
            &[ChatMessage { role: Role::User, content: prompt, tool_calls: None, tool_call_id: None }],
        ).await {
            Ok(resp) => resp.content,
            Err(_) => None,
        };

        match summary {
            Some(s) if !s.trim().is_empty() => {
                // Success: drop the old messages and append summary to existing one.
                self.recent_messages.drain(..cutoff);
                if self.history_summary.is_empty() {
                    self.history_summary = s;
                } else {
                    self.history_summary = format!("{}\n{}", self.history_summary, s);
                }
            }
            _ => {
                // LLM failed — leave recent_messages alone, retry on next overflow.
            }
        }
    }
}

// ── Natural Language Commands ────────────────────────────────

impl Agent {
    fn handle_natural_command(&mut self, input: &str) -> Option<String> {
        let trimmed = input.trim();

        // Slash commands always intercept
        if trimmed.starts_with('/') {
            return Some(self.handle_slash_command(trimmed));
        }

        // Natural-language shortcuts: only fire on short, intent-only inputs.
        // 长句包含 "费用" 之类的词不该被劫持 — 让 LLM 处理。
        if trimmed.chars().count() > 20 {
            return None;
        }

        let lower = trimmed.to_lowercase();
        const SKILL_PHRASES: &[&str] = &[
            "你都会什么", "你会什么", "你学会了什么", "你有哪些技能",
            "你的技能", "show skills", "list skills",
        ];
        if SKILL_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(self.format_skills());
        }

        const COST_PHRASES: &[&str] = &[
            "花了多少", "花了多少钱", "总共花了", "用了多少 token",
            "用了多少tok", "一共花了", "本月花了", "本次花了",
        ];
        if COST_PHRASES.iter().any(|p| lower.contains(p)) {
            return Some(self.format_cost());
        }

        None
    }

    fn handle_slash_command(&mut self, cmd: &str) -> String {
        let parts: Vec<&str> = cmd.splitn(2, ' ').collect();
        let command = parts[0];
        let arg = parts.get(1).copied().unwrap_or("");

        match command {
            "/help" => {
                "🌿 EvoMoss 命令\n\n\
                 直接说话就行，也可以用这些命令：\n\
                 /help        查看帮助\n\
                 /skills      查看已学会的技能\n\
                 /cost        查看费用\n\
                 /sessions    查看对话列表\n\
                 /new [名称]  新建对话\n\
                 /pin         置顶当前对话\n\
                 /rename XX   重命名当前对话\n\n\
                 或者直接问我「你都会什么」「花了多少钱」".into()
            }
            "/skills" => self.format_skills(),
            "/cost" => self.format_cost(),
            "/sessions" => {
                let sessions = self.list_sessions();
                if sessions.is_empty() {
                    return "还没有对话记录。".into();
                }
                let mut lines = vec!["📋 对话列表：\n".to_string()];
                for (id, name, pinned, msg_count) in &sessions {
                    let pin = if *pinned { "📌 " } else { "  " };
                    let current = if id == &self.session_id { " ← 当前" } else { "" };
                    lines.push(format!("{}{}（{}条消息）{}", pin, name, msg_count, current));
                }
                lines.join("\n")
            }
            "/new" => {
                let name = if arg.is_empty() { "新对话" } else { arg };
                match self.new_session(name, &std::env::current_dir().unwrap_or_default().display().to_string()) {
                    Ok(_id) => format!("✓ 已创建新对话「{}」", name),
                    Err(e) => format!("创建失败: {}", e),
                }
            }
            "/pin" => {
                match self.toggle_pin(&self.session_id) {
                    Ok(pinned) => if pinned { "📌 已置顶".into() } else { "已取消置顶".into() },
                    Err(e) => format!("操作失败: {}", e),
                }
            }
            "/rename" => {
                if arg.is_empty() {
                    return "用法: /rename 新名称".into();
                }
                match self.rename_session(&self.session_id, arg) {
                    Ok(()) => format!("✓ 已重命名为「{}」", arg),
                    Err(e) => format!("重命名失败: {}", e),
                }
            }
            _ => format!("未知命令: {}，输入 /help 查看帮助", command),
        }
    }

    pub fn format_skills(&self) -> String {
        let skills = self.memory.list_skills();
        if skills.is_empty() {
            return "我还没有学会任何技能。跟我多聊聊，我会自动从经验中学习！".into();
        }

        let mut lines = vec!["🌿 我学会了这些：\n".to_string()];
        for (name, desc, count, _rate, avg_tok) in &skills {
            let proficiency = if *count > 10 { "很熟练了" }
                else if *count > 5 { "比较熟了" }
                else { "还在学" };
            lines.push(format!(
                "  ✓ {}  {}（做了{}次，{}，均耗 {} tok）",
                name, desc, count, proficiency, avg_tok
            ));
        }
        lines.join("\n")
    }

    fn format_cost(&self) -> String {
        let cost = self.estimate_cost(self.session_tokens as u32);
        let (saved_tok, saved_cny) = self.memory.savings_estimate();

        let mut lines = vec![format!(
            "本次对话：{} tok · ¥{:.3}",
            self.session_tokens, cost
        )];

        if saved_tok > 0 {
            lines.push(format!(
                "因为学会了技能，累计省了 {} tok（约 ¥{:.2}）🎉",
                saved_tok, saved_cny
            ));
        }

        lines.join("\n")
    }
}

// ── Helpers ─────────────────────────────────────────────────

impl Agent {
    /// Rough cost estimate: DeepSeek pricing as baseline
    fn estimate_cost(&self, tokens: u32) -> f64 {
        // DeepSeek: ~¥1/1M input, ¥2/1M output — average ¥1.5/1M
        (tokens as f64) / 1_000_000.0 * 1.5
    }

    /// Validate skill contract: check preconditions and expected effects
    #[allow(dead_code)]
    fn validate_contract(&self, skill: &Skill, user_input: &str, _response: &str, _outcome: Outcome) {
        let contract = &skill.contract;
        if contract.preconditions.is_empty() && contract.expected_effects.is_empty() {
            return; // No contract to validate
        }

        // Check preconditions: user input should contain/relate to each precondition keyword
        for precondition in &contract.preconditions {
            let keywords: Vec<&str> = precondition.split_whitespace().collect();
            let input_lower = user_input.to_lowercase();
            let matched = keywords.iter().any(|k| input_lower.contains(&k.to_lowercase()));
            if !matched && !keywords.is_empty() {
                // Precondition not met — future: log or adjust pass rate
            }
        }

        // Check expected effects: response should contain evidence of each effect
        for effect in &contract.expected_effects {
            let _effect_words: Vec<&str> = effect.split_whitespace()
                .filter(|s| s.len() > 1 && !s.starts_with('(') && !s.contains('%'))
                .collect();
            // Soft validation: we log but don't fail on missing effect keywords
        }
    }
}

fn derive_outcome(trace_steps: &[TraceStep]) -> Outcome {
    if trace_steps.is_empty() { return Outcome::Success; }
    if trace_steps.iter().all(|s| s.success) { Outcome::Success }
    else if trace_steps.iter().any(|s| s.success) { Outcome::Partial }
    else { Outcome::Failed }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max { return s; }
    match s.char_indices().take_while(|(i, _)| *i < max).last() {
        Some((i, c)) => &s[..i + c.len_utf8()],
        None => "",
    }
}
