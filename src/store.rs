// Session store — SQLite for queries + file folders for user visibility
// Users see folders in Finder, system queries SQLite for speed



use crate::types::{Session, Role, Message};
use chrono::Utc;
use rusqlite::{params, Connection, Row};
use std::fs;
use std::path::PathBuf;

const SESSION_COLS: &str = "id, name, pinned, working_dir, model, tokens_total, cost_total, message_count, created_at, updated_at";

fn session_from_row(row: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        name: row.get(1)?,
        pinned: row.get::<_, i32>(2)? != 0,
        working_dir: row.get(3)?,
        model: row.get(4)?,
        tokens_total: row.get::<_, i64>(5)? as u64,
        cost_total: row.get(6)?,
        message_count: row.get(7)?,
        created_at: row.get::<_, String>(8)?.parse().unwrap_or_else(|_| Utc::now()),
        updated_at: row.get::<_, String>(9)?.parse().unwrap_or_else(|_| Utc::now()),
    })
}

pub struct SessionStore {
    db: Connection,
    sessions_dir: PathBuf,
}

impl SessionStore {
    pub fn new(db: Connection, sessions_dir: PathBuf) -> Result<Self, String> {
        let store = Self { db, sessions_dir };
        store.init()?;
        Ok(store)
    }

    fn init(&self) -> Result<(), String> {
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id          TEXT PRIMARY KEY,
                name        TEXT NOT NULL,
                pinned      INTEGER DEFAULT 0,
                working_dir TEXT NOT NULL,
                model       TEXT NOT NULL,
                tokens_total INTEGER DEFAULT 0,
                cost_total  REAL DEFAULT 0.0,
                message_count INTEGER DEFAULT 0,
                created_at  TEXT NOT NULL,
                updated_at  TEXT NOT NULL
            );"
        ).map_err(|e| format!("初始化失败: {}", e))?;
        Ok(())
    }

    /// Create a new session — creates both DB record and folder
    pub fn create(&self, name: &str, working_dir: &str, model: &str) -> Result<Session, String> {
        let id = uuid::Uuid::new_v4()
            .to_string()
            .split('-')
            .next()
            .unwrap_or("session")
            .to_string();

        let now = Utc::now();
        let session = Session {
            id: id.clone(),
            name: name.into(),
            pinned: false,
            working_dir: working_dir.into(),
            model: model.into(),
            tokens_total: 0,
            cost_total: 0.0,
            message_count: 0,
            created_at: now,
            updated_at: now,
        };

        // DB record
        self.db.execute(
            "INSERT INTO sessions (id, name, pinned, working_dir, model, tokens_total, cost_total, message_count, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session.id,
                session.name,
                session.pinned as i32,
                session.working_dir,
                session.model,
                session.tokens_total as i64,
                session.cost_total,
                session.message_count,
                session.created_at.to_rfc3339(),
                session.updated_at.to_rfc3339(),
            ],
        ).map_err(|e| format!("创建失败: {}", e))?;

        // Create folder + meta.toml
        let folder = self.sessions_dir.join(&id);
        fs::create_dir_all(&folder).map_err(|e| format!("创建文件夹失败: {}", e))?;
        self.write_meta(&session)?;

        // Create empty messages file
        let msgs_path = folder.join("messages.jsonl");
        fs::write(&msgs_path, "").map_err(|e| format!("创建消息文件失败: {}", e))?;

        Ok(session)
    }

    /// List all sessions (pinned first, then by updated_at desc)
    pub fn list(&self) -> Result<Vec<Session>, String> {
        let sql = format!("SELECT {} FROM sessions ORDER BY pinned DESC, updated_at DESC", SESSION_COLS);
        let mut stmt = self.db.prepare(&sql)
            .map_err(|e| format!("查询失败: {}", e))?;

        let rows = stmt.query_map([], session_from_row)
            .map_err(|e| format!("查询失败: {}", e))?;

        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Get a session by ID or name
    pub fn get(&self, id: &str) -> Result<Option<Session>, String> {
        // Try exact ID match first
        if let Some(session) = self.query_by_id(id)? {
            return Ok(Some(session));
        }
        // Fallback: try matching by name
        self.query_by_name(id)
    }

    fn query_by_id(&self, id: &str) -> Result<Option<Session>, String> {
        let sql = format!("SELECT {} FROM sessions WHERE id = ?1", SESSION_COLS);
        let mut stmt = self.db.prepare(&sql)
            .map_err(|e| format!("查询失败: {}", e))?;

        let mut rows = stmt.query_map(params![id], session_from_row)
            .map_err(|e| format!("查询失败: {}", e))?;

        match rows.next() {
            Some(Ok(s)) => Ok(Some(s)),
            _ => Ok(None),
        }
    }

    fn query_by_name(&self, name: &str) -> Result<Option<Session>, String> {
        let sql = format!("SELECT {} FROM sessions WHERE name = ?1 LIMIT 1", SESSION_COLS);
        let mut stmt = self.db.prepare(&sql)
            .map_err(|e| format!("查询失败: {}", e))?;

        let mut rows = stmt.query_map(params![name], session_from_row)
            .map_err(|e| format!("查询失败: {}", e))?;

        match rows.next() {
            Some(Ok(s)) => Ok(Some(s)),
            _ => Ok(None),
        }
    }

    /// Toggle pin status
    pub fn toggle_pin(&self, id: &str) -> Result<bool, String> {
        let session = self.get(id)?.ok_or("对话不存在")?;
        let new_pin = !session.pinned;

        self.db.execute(
            "UPDATE sessions SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
            params![new_pin as i32, Utc::now().to_rfc3339(), session.id],
        ).map_err(|e| format!("更新失败: {}", e))?;

        // Update meta.toml
        let mut session = session;
        session.pinned = new_pin;
        self.write_meta(&session)?;

        Ok(new_pin)
    }

    /// Rename a session
    pub fn rename(&self, id: &str, new_name: &str) -> Result<(), String> {
        let session = self.get(id)?.ok_or("对话不存在")?;

        self.db.execute(
            "UPDATE sessions SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![new_name, Utc::now().to_rfc3339(), session.id],
        ).map_err(|e| format!("更新失败: {}", e))?;

        let mut session = session;
        session.name = new_name.into();
        self.write_meta(&session)?;

        Ok(())
    }

    /// Delete a session (folder + DB)
    #[allow(dead_code)]
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let session = self.get(id)?.ok_or("对话不存在")?;

        self.db.execute(
            "DELETE FROM sessions WHERE id = ?1",
            params![session.id],
        ).map_err(|e| format!("删除失败: {}", e))?;

        let folder = self.sessions_dir.join(&session.id);
        if folder.exists() {
            fs::remove_dir_all(folder).map_err(|e| format!("删除文件夹失败: {}", e))?;
        }

        Ok(())
    }

    /// Append a message to session
    pub fn append_message(&self, session_id: &str, message: &Message) -> Result<(), String> {
        let folder = self.sessions_dir.join(session_id);
        let msgs_path = folder.join("messages.jsonl");

        let mut record = serde_json::json!({
            "role": match message.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            },
            "content": message.content,
            "tokens": message.tokens,
        });
        if let Some(tcs) = &message.tool_calls {
            record["tool_calls"] = serde_json::to_value(tcs).unwrap_or(serde_json::Value::Null);
        }
        if let Some(id) = &message.tool_call_id {
            record["tool_call_id"] = serde_json::Value::String(id.clone());
        }

        // Append line to jsonl
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&msgs_path)
            .map_err(|e| format!("打开消息文件失败: {}", e))?;

        use std::io::Write;
        writeln!(file, "{}", record).map_err(|e| format!("写入失败: {}", e))?;

        // Update counters
        let now = Utc::now();
        self.db.execute(
            "UPDATE sessions SET
                tokens_total = tokens_total + ?1,
                message_count = message_count + 1,
                updated_at = ?2
             WHERE id = ?3",
            params![message.tokens as i64, now.to_rfc3339(), session_id],
        ).map_err(|e| format!("更新失败: {}", e))?;

        // Update meta.toml to keep it in sync
        if let Some(session) = self.get(session_id)? {
            self.write_meta(&session)?;
        }

        Ok(())
    }

    /// Load messages from a session
    pub fn load_messages(&self, session_id: &str) -> Result<Vec<Message>, String> {
        let msgs_path = self.sessions_dir.join(session_id).join("messages.jsonl");
        if !msgs_path.exists() { return Ok(Vec::new()); }

        let content = fs::read_to_string(&msgs_path)
            .map_err(|e| format!("读取消息失败: {}", e))?;

        let messages: Vec<Message> = content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|line| {
                let v: serde_json::Value = serde_json::from_str(line).ok()?;
                let tool_calls: Option<Vec<crate::types::ToolCall>> = v.get("tool_calls")
                    .and_then(|tc| serde_json::from_value(tc.clone()).ok());
                let tool_call_id = v.get("tool_call_id")
                    .and_then(|s| s.as_str())
                    .map(String::from);
                Some(Message {
                    role: match v["role"].as_str()? {
                        "system" => Role::System,
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        _ => Role::Tool,
                    },
                    content: v["content"].as_str()?.into(),
                    tool_calls,
                    tool_call_id,
                    tokens: v["tokens"].as_u64().unwrap_or(0) as u32,
                })
            })
            .collect();

        Ok(messages)
    }
}

// ── Meta.toml read/write ────────────────────────────────────

impl SessionStore {
    fn write_meta(&self, session: &Session) -> Result<(), String> {
        let folder = self.sessions_dir.join(&session.id);
        let meta_path = folder.join("meta.toml");

        let meta = format!(
            "name = {}\n\
             pinned = {}\n\
             working_dir = {}\n\
             model = {}\n\
             created_at = \"{}\"\n\
             updated_at = \"{}\"\n\
             total_tokens = {}\n\
             total_cost = {:.3}\n\
             message_count = {}\n",
            toml_escape(&session.name),
            session.pinned,
            toml_escape(&session.working_dir),
            toml_escape(&session.model),
            session.created_at.to_rfc3339(),
            session.updated_at.to_rfc3339(),
            session.tokens_total,
            session.cost_total,
            session.message_count,
        );

        fs::write(&meta_path, meta).map_err(|e| format!("写入 meta 失败: {}", e))?;
        Ok(())
    }
}

fn toml_escape(s: &str) -> String {
    if s.contains('"') || s.contains('\\') || s.contains('\n') {
        format!("{:?}", s)
    } else {
        format!("\"{}\"", s)
    }
}
