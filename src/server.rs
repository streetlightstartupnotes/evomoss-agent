// Web Server — axum + SSE streaming + embedded HTML
// `evomoss server` starts this

use crate::agent::Agent;
use crate::config;
use crate::remind::ReminderStore;
use axum::{
    extract::{Path, State},
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::Mutex;
use tower_http::cors::CorsLayer;

// ── Shared State ────────────────────────────────────────────

pub struct AppState {
    pub agent: Mutex<Agent>,
}

// ── Server ──────────────────────────────────────────────────

pub async fn run_server(agent: Agent, port: u16) -> Result<(), String> {
    let mut agent = agent;
    agent.set_silent(true);
    let state = Arc::new(AppState {
        agent: Mutex::new(agent),
    });

    // Start reminder scheduler background task (before moving state into router)
    let scheduler_state = state.clone();
    tokio::spawn(async move {
        reminder_scheduler(scheduler_state).await;
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/api/chat", post(chat_handler))
        .route("/api/sessions", get(sessions_handler))
        .route("/api/sessions/:id/messages", get(session_messages_handler))
        .route("/api/sessions/:id/select", post(session_select_handler))
        .route("/api/skills", get(skills_handler))
        .route("/api/reminders", get(reminders_handler))
        .route("/api/config", get(config_get_handler).post(config_post_handler));

    let bind = std::env::var("EVOMOSS_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let default_origin = format!("http://localhost:{}", port);
    let allow_origin = std::env::var("EVOMOSS_CORS_ORIGIN").unwrap_or(default_origin);
    let cors = match allow_origin.parse::<axum::http::HeaderValue>() {
        Ok(hv) => CorsLayer::new()
            .allow_origin(hv)
            .allow_methods([axum::http::Method::GET, axum::http::Method::POST])
            .allow_headers([axum::http::header::CONTENT_TYPE]),
        Err(_) => CorsLayer::new(),
    };

    let app = app
        .layer(cors)
        .with_state(state);

    let addr = format!("{}:{}", bind, port);
    println!("  🌿 EvoMoss Web: http://{}:{}", bind, port);

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("启动失败: {}", e))?;

    axum::serve(listener, app)
        .await
        .map_err(|e| format!("服务错误: {}", e))
}

// ── Routes ──────────────────────────────────────────────────

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

#[derive(Deserialize)]
struct ChatRequest {
    message: String,
    session_id: Option<String>,
}

async fn chat_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ChatRequest>,
) -> impl IntoResponse {
    let mut agent = state.agent.lock().await;
    if let Some(sid) = &req.session_id {
        if sid != agent.session_id() {
            let _ = agent.switch_session(sid);
        }
    }
    let response = agent.chat(&req.message).await;
    let _ = agent.try_evolve();
    Json(serde_json::json!({ "response": response }))
}

async fn sessions_handler(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let agent = state.agent.lock().await;
    let current = agent.session_id().to_string();
    let sessions = agent.list_sessions();
    let json_sessions: Vec<serde_json::Value> = sessions
        .into_iter()
        .map(|(id, name, pinned, msg_count)| {
            serde_json::json!({
                "id": id,
                "name": name,
                "pinned": pinned,
                "message_count": msg_count,
            })
        })
        .collect();
    Json(serde_json::json!({ "sessions": json_sessions, "current": current }))
}

async fn session_messages_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let agent = state.agent.lock().await;
    let msgs: Vec<serde_json::Value> = agent
        .session_messages(&id)
        .into_iter()
        .map(|(role, content)| serde_json::json!({ "role": role, "content": content }))
        .collect();
    Json(serde_json::json!({ "messages": msgs }))
}

async fn session_select_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let mut agent = state.agent.lock().await;
    match agent.switch_session(&id) {
        Ok(()) => Json(serde_json::json!({ "ok": true, "current": id })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

async fn skills_handler(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let agent = state.agent.lock().await;
    let skills = agent.format_skills();
    Json(serde_json::json!({ "skills": skills }))
}

async fn reminders_handler(
    State(_state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let store = ReminderStore::new(config::crons_dir());
    match store.list() {
        Ok(reminders) => {
            let json_reminders: Vec<serde_json::Value> = reminders
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "name": r.name,
                        "schedule": r.natural,
                        "enabled": r.enabled,
                        "last_run": r.last_run.map(|t| t.to_rfc3339()),
                    })
                })
                .collect();
            Json(serde_json::json!({ "reminders": json_reminders }))
        }
        Err(_) => Json(serde_json::json!({ "reminders": [] })),
    }
}

// ── Config (model / provider hot-swap) ─────────────────────

#[derive(Deserialize)]
struct ConfigUpdate {
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    anthropic_format: Option<bool>,
    max_tokens: Option<u32>,
    light_model: Option<String>,
}

async fn config_get_handler() -> impl IntoResponse {
    match config::load() {
        Ok(cfg) => Json(serde_json::json!({
            "model": cfg.model.model,
            "base_url": cfg.model.base_url,
            "api_key": cfg.model.api_key,
            "anthropic_format": cfg.model.anthropic_format,
            "max_tokens": cfg.model.max_tokens,
            "light_model": cfg.model.light_model,
        })),
        Err(e) => Json(serde_json::json!({ "error": e })),
    }
}

async fn config_post_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ConfigUpdate>,
) -> impl IntoResponse {
    let mut cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };
    if let Some(v) = req.model { cfg.model.model = v; }
    if let Some(v) = req.base_url {
        // Reject obvious foot-guns: localhost / private IPs / non-http schemes.
        if let Err(e) = crate::tools::validate_public_url(&v) {
            return Json(serde_json::json!({ "ok": false, "error": format!("base_url 不合法: {}", e) }));
        }
        cfg.model.base_url = v;
    }
    if let Some(v) = req.api_key { if !v.is_empty() { cfg.model.api_key = v; } }
    if let Some(v) = req.anthropic_format { cfg.model.anthropic_format = v; }
    if let Some(v) = req.max_tokens { cfg.model.max_tokens = v; }
    if let Some(v) = req.light_model {
        cfg.model.light_model = if v.is_empty() { None } else { Some(v) };
    }

    if let Err(e) = config::save(&cfg) {
        return Json(serde_json::json!({ "ok": false, "error": e }));
    }

    let mut agent = state.agent.lock().await;
    agent.reload_model(cfg.model.clone());

    Json(serde_json::json!({ "ok": true, "model": cfg.model.model }))
}

// ── Reminder Scheduler ─────────────────────────────────────

async fn reminder_scheduler(state: Arc<AppState>) {
    println!("  ⏰ 提醒调度器已启动");
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;

        let store = ReminderStore::new(config::crons_dir());
        let due = match store.due_now() {
            Ok(due) => due,
            Err(_) => continue,
        };

        for reminder in due {
            println!("  ⏰ 执行提醒: {}", reminder.name);

            let mut agent = state.agent.lock().await;
            let result = agent.chat(&reminder.prompt).await;
            let _ = agent.try_evolve();
            drop(agent); // Release lock immediately

            // Log result (in production: send via notify channel)
            let preview: String = result.chars().take(100).collect();
            println!("  ⏰ 提醒「{}」完成: {}...", reminder.name, preview);

            let _ = store.mark_executed(&reminder.id, &result);
        }
    }
}
