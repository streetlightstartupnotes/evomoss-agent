// EvoMoss types — zero bloat, every field earns its tokens



use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── LLM ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Internal tracking (not sent to LLM)
    #[serde(skip)]
    pub tokens: u32,
}

/// Message type for LLM chat context — carries tool_calls through the conversation
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Set on Tool-role messages to link back to the originating tool_call.id
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct LlmResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    #[allow(dead_code)]
    pub finish_reason: Option<String>,
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

// ── Tools ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value, // JSON Schema
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub output: String,
    pub success: bool,
}

// ── Memory Bank (Skill + Trace = unified) ───────────────────

/// A learned experience — distilled from repeated traces
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub instructions: String, // The actual prompt sent to LLM
    pub trigger_patterns: Vec<String>,
    pub relevant_tools: Vec<String>, // Pre-filtered tool list
    pub source: SkillSource,
    pub stats: SkillStats,
    pub contract: SkillContract,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillStats {
    pub usage_count: u32,
    pub success_count: u32,
    pub total_tokens: u64,
    pub last_used: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillContract {
    pub preconditions: Vec<String>,
    pub expected_effects: Vec<String>,
    pub pass_rate: f64,
    pub avg_tokens: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    BuiltIn,
    User,
    Evolved, // Materialized from traces
}

/// A single task execution record — raw experience
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trace {
    pub id: String,
    pub session_id: String,
    pub user_input: String,
    pub matched_skill: Option<String>, // None = explored from scratch
    pub steps: Vec<TraceStep>,
    pub outcome: Outcome,
    pub tokens_total: u32,
    pub duration_ms: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceStep {
    pub tool_name: String,
    pub arguments_summary: String, // ≤100 chars
    pub result_summary: String,    // ≤100 chars (distilled)
    pub success: bool,
    pub tokens_used: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Partial,
    Failed,
}

// ── Session (user-visible: "对话") ──────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
    pub pinned: bool,
    pub working_dir: String,
    pub model: String,
    pub tokens_total: u64,
    pub cost_total: f64, // CNY
    pub message_count: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ── Remind (定时提醒, user-visible) ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reminder {
    pub id: String,
    pub name: String,
    pub prompt: String,       // What to do
    pub schedule: String,     // Cron expression
    pub natural: String,      // "每天早上9点"
    pub enabled: bool,
    pub channel: NotifyChannel,
    pub last_run: Option<DateTime<Utc>>,
    pub last_result: Option<String>,
    pub last_tokens: Option<u32>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NotifyChannel {
    Cli,
    Web,
}

// ── Config ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub model: ModelConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub display: DisplayConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub api_key: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub anthropic_format: bool,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Lightweight model for routing/distillation (optional)
    #[serde(default)]
    pub light_model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(default = "default_true")]
    pub evolution_enabled: bool,
    #[serde(default = "default_materialize_threshold")]
    pub materialize_threshold: u32,
    #[serde(default = "default_refine_threshold")]
    pub refine_consecutive_failures: u32,
    #[serde(default = "default_dormant_days")]
    pub dormant_days: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            evolution_enabled: true,
            materialize_threshold: 3,
            refine_consecutive_failures: 5,
            dormant_days: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: 7070 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    /// Show token count in message footer
    #[serde(default = "default_true")]
    pub show_tokens: bool,
    /// Show cost in CNY
    #[serde(default = "default_true")]
    pub show_cost: bool,
    /// Language for UI text
    #[serde(default = "default_lang")]
    pub lang: String,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            show_tokens: true,
            show_cost: true,
            lang: "zh".into(),
        }
    }
}

// ── Defaults ────────────────────────────────────────────────

fn default_true() -> bool { true }
fn default_base_url() -> String { "https://api.openai.com/v1".into() }
fn default_model() -> String { "gpt-4o".into() }
fn default_max_tokens() -> u32 { 8192 }
fn default_port() -> u16 { 7070 }
fn default_materialize_threshold() -> u32 { 3 }
fn default_refine_threshold() -> u32 { 5 }
fn default_dormant_days() -> u32 { 60 }
fn default_lang() -> String { "zh".into() }
