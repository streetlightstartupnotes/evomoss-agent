// LLM client — OpenAI + Anthropic formats, streaming, dual model



use crate::types::{ChatMessage, LlmResponse, ModelConfig, Role, ToolCall, ToolDef, TokenUsage};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

pub struct LlmClient {
    client: Client,
    config: ModelConfig,
}

impl LlmClient {
    pub fn new(config: ModelConfig) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .expect("HTTP client init failed");
        Self { client, config }
    }

    pub fn model_name(&self) -> &str {
        &self.config.model
    }

    /// Single chat completion — returns full response (no streaming)
    pub async fn chat(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<LlmResponse, String> {
        if self.config.anthropic_format {
            self.anthropic_chat(system, messages, tools).await
        } else {
            self.openai_chat(system, messages, tools).await
        }
    }

    /// Streaming chat — calls `on_token` for each chunk, returns final response
    pub async fn chat_stream(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        on_token: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<LlmResponse, String> {
        if self.config.anthropic_format {
            self.anthropic_stream(system, messages, tools, on_token).await
        } else {
            self.openai_stream(system, messages, tools, on_token).await
        }
    }

    /// Use lightweight model for routing / distillation (cheaper)
    pub async fn chat_light(
        &self,
        system: &str,
        messages: &[ChatMessage],
    ) -> Result<LlmResponse, String> {
        let Some(light_model) = self.config.light_model.clone() else {
            // Fallback to main model if no light model configured
            return self.chat(system, messages, &[]).await;
        };

        // Reuse current client (connection pool, timeout), only swap the model name.
        let mut cfg = self.config.clone();
        cfg.model = light_model;
        let tmp = LlmClient { client: self.client.clone(), config: cfg };
        if tmp.config.anthropic_format {
            tmp.anthropic_chat(system, messages, &[]).await
        } else {
            tmp.openai_chat(system, messages, &[]).await
        }
    }
}

// ── OpenAI Format ───────────────────────────────────────────

impl LlmClient {
    async fn openai_chat(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<LlmResponse, String> {
        let body = self.openai_body(system, messages, tools, false);
        let url = format!("{}/chat/completions", self.config.base_url);

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("请求失败: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("API 错误 ({}): {}", status, text));
        }

        let data: Value = resp
            .json()
            .await
            .map_err(|e| format!("解析响应失败: {}", e))?;

        Ok(self.parse_openai_response(&data))
    }

    async fn openai_stream(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        on_token: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<LlmResponse, String> {
        let body = self.openai_body(system, messages, tools, true);
        let url = format!("{}/chat/completions", self.config.base_url);

        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("连接失败: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("API 错误 ({}): {}", status, text));
        }

        let stream = resp.bytes_stream().eventsource();
        let mut full_content = String::new();
        let mut tool_calls_map: std::collections::BTreeMap<usize, ToolCall> = std::collections::BTreeMap::new();
        let mut usage = TokenUsage::default();

        #[derive(serde::Deserialize)]
        struct StreamChunk {
            choices: Option<Vec<StreamChoice>>,
            usage: Option<StreamUsage>,
        }
        #[derive(serde::Deserialize)]
        struct StreamChoice {
            delta: StreamDelta,
            #[allow(dead_code)]
            finish_reason: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct StreamDelta {
            content: Option<String>,
            tool_calls: Option<Vec<StreamToolCall>>,
        }
        #[derive(serde::Deserialize)]
        struct StreamToolCall {
            index: Option<usize>,
            id: Option<String>,
            function: Option<StreamFunction>,
        }
        #[derive(serde::Deserialize)]
        struct StreamFunction {
            name: Option<String>,
            arguments: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct StreamUsage {
            prompt_tokens: Option<u32>,
            completion_tokens: Option<u32>,
            total_tokens: Option<u32>,
        }

        let mut stream = std::pin::pin!(stream);
        while let Some(event) = stream.next().await {
            let event = event.map_err(|e| format!("流解析错误: {}", e))?;
            if event.data == "[DONE]" { break; }

            let chunk: StreamChunk = match serde_json::from_str(&event.data) {
                Ok(c) => c,
                Err(_) => continue,
            };

            if let Some(u) = chunk.usage {
                usage.prompt_tokens = u.prompt_tokens.unwrap_or(0);
                usage.completion_tokens = u.completion_tokens.unwrap_or(0);
                usage.total_tokens = u.total_tokens.unwrap_or(0);
            }

            if let Some(choices) = chunk.choices {
                for choice in choices {
                    // Text content
                    if let Some(text) = &choice.delta.content {
                        on_token(text);
                        full_content.push_str(text);
                    }
                    // Tool calls (streamed incrementally)
                    if let Some(tcs) = choice.delta.tool_calls {
                        for tc in tcs {
                            let idx = tc.index.unwrap_or(0);
                            let entry = tool_calls_map.entry(idx).or_insert_with(|| ToolCall {
                                id: String::new(),
                                name: String::new(),
                                arguments: String::new(),
                            });
                            if let Some(id) = tc.id { entry.id = id; }
                            if let Some(f) = tc.function {
                                if let Some(n) = f.name { entry.name = n; }
                                if let Some(a) = f.arguments { entry.arguments.push_str(&a); }
                            }
                        }
                    }
                }
            }
        }

        let content = if full_content.is_empty() { None } else { Some(full_content) };
        let tool_calls: Vec<ToolCall> = tool_calls_map.into_values().collect();

        Ok(LlmResponse {
            content,
            tool_calls,
            finish_reason: Some("stop".into()),
            usage,
        })
    }

    fn openai_body(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        stream: bool,
    ) -> Value {
        let mut msgs = vec![json!({"role": "system", "content": system})];
        for msg in messages {
            match msg.role {
                Role::Tool => {
                    // OpenAI format: tool result = role "tool" + tool_call_id link
                    let call_id = msg.tool_call_id.as_deref().unwrap_or("");
                    msgs.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": msg.content,
                    }));
                }
                Role::Assistant => {
                    let mut m = json!({
                        "role": "assistant",
                        "content": if msg.content.is_empty() { Value::Null } else { json!(msg.content) },
                    });
                    if let Some(tcs) = &msg.tool_calls {
                        m["tool_calls"] = json!(tcs.iter().map(|tc| json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments,
                            }
                        })).collect::<Vec<_>>());
                    }
                    msgs.push(m);
                }
                _ => {
                    msgs.push(json!({
                        "role": match msg.role {
                            Role::System => "system",
                            Role::User => "user",
                            _ => "user",
                        },
                        "content": msg.content,
                    }));
                }
            }
        }

        let mut body = json!({
            "model": self.config.model,
            "messages": msgs,
            "max_tokens": self.config.max_tokens,
            "stream": stream,
        });

        if !tools.is_empty() {
            body["tools"] = json!(tools.iter().map(|t| json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                }
            })).collect::<Vec<_>>());
        }

        body
    }

    fn parse_openai_response(&self, data: &Value) -> LlmResponse {
        let choice = &data["choices"][0];
        let msg = &choice["message"];

        let content = msg["content"].as_str().filter(|s| !s.is_empty()).map(String::from);

        let tool_calls = msg["tool_calls"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|tc| ToolCall {
                        id: tc["id"].as_str().unwrap_or_default().into(),
                        name: tc["function"]["name"].as_str().unwrap_or_default().into(),
                        arguments: tc["function"]["arguments"].as_str().unwrap_or_default().into(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let usage = TokenUsage {
            prompt_tokens: data["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as u32,
            completion_tokens: data["usage"]["completion_tokens"].as_u64().unwrap_or(0) as u32,
            total_tokens: data["usage"]["total_tokens"].as_u64().unwrap_or(0) as u32,
        };

        LlmResponse {
            content,
            tool_calls,
            finish_reason: choice["finish_reason"].as_str().map(String::from),
            usage,
        }
    }
}

// ── Anthropic Format ────────────────────────────────────────

impl LlmClient {
    async fn anthropic_chat(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
    ) -> Result<LlmResponse, String> {
        let body = self.anthropic_body(system, messages, tools, false);

        let resp = self
            .client
            .post(format!("{}/messages", self.config.base_url.trim_end_matches('/')))
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("请求失败: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("API 错误 ({}): {}", status, text));
        }

        let data: Value = resp
            .json()
            .await
            .map_err(|e| format!("解析响应失败: {}", e))?;

        Ok(self.parse_anthropic_response(&data))
    }

    async fn anthropic_stream(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        on_token: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<LlmResponse, String> {
        let body = self.anthropic_body(system, messages, tools, true);

        let resp = self
            .client
            .post(format!("{}/messages", self.config.base_url.trim_end_matches('/')))
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("连接失败: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("API 错误 ({}): {}", status, text));
        }

        let stream = resp.bytes_stream().eventsource();
        let mut full_content = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut current_tool_id = String::new();
        let mut current_tool_name = String::new();
        let mut current_tool_args = String::new();
        let mut usage = TokenUsage::default();
        let mut input_tokens: u32 = 0;

        let mut stream = std::pin::pin!(stream);
        while let Some(event) = stream.next().await {
            let event = event.map_err(|e| format!("流解析错误: {}", e))?;
            let data: Value = match serde_json::from_str(&event.data) {
                Ok(d) => d,
                Err(_) => continue,
            };

            match data["type"].as_str() {
                Some("message_start") => {
                    if let Some(u) = data["message"]["usage"].as_object() {
                        input_tokens = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    }
                }
                Some("content_block_delta") => {
                    let delta = &data["delta"];
                    match delta["type"].as_str() {
                        Some("text_delta") => {
                            if let Some(text) = delta["text"].as_str() {
                                on_token(text);
                                full_content.push_str(text);
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(args) = delta["partial_json"].as_str() {
                                current_tool_args.push_str(args);
                            }
                        }
                        _ => {}
                    }
                }
                Some("content_block_start") => {
                    let block = &data["content_block"];
                    if block["type"].as_str() == Some("tool_use") {
                        current_tool_id = block["id"].as_str().unwrap_or_default().into();
                        current_tool_name = block["name"].as_str().unwrap_or_default().into();
                        current_tool_args.clear();
                    }
                }
                Some("content_block_stop") => {
                    if !current_tool_id.is_empty() {
                        tool_calls.push(ToolCall {
                            id: std::mem::take(&mut current_tool_id),
                            name: std::mem::take(&mut current_tool_name),
                            arguments: std::mem::take(&mut current_tool_args),
                        });
                    }
                }
                Some("message_delta") => {
                    if let Some(u) = data["usage"].as_object() {
                        let output_tokens = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        usage = TokenUsage {
                            prompt_tokens: input_tokens,
                            completion_tokens: output_tokens,
                            total_tokens: input_tokens + output_tokens,
                        };
                    }
                }
                _ => {}
            }
        }

        let content = if full_content.is_empty() { None } else { Some(full_content) };

        Ok(LlmResponse {
            content,
            tool_calls,
            finish_reason: Some("end_turn".into()),
            usage,
        })
    }

    fn anthropic_body(
        &self,
        system: &str,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        stream: bool,
    ) -> Value {
        let mut msgs: Vec<Value> = Vec::new();
        for msg in messages {
            if msg.role == Role::System { continue; } // Anthropic uses top-level system
            match msg.role {
                Role::Tool => {
                    // Anthropic format: tool_result with tool_use_id
                    let call_id = msg.tool_call_id.as_deref().unwrap_or("");
                    msgs.push(json!({
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": msg.content,
                        }],
                    }));
                }
                Role::Assistant => {
                    if let Some(tcs) = &msg.tool_calls {
                        let mut blocks: Vec<Value> = Vec::new();
                        if !msg.content.is_empty() {
                            blocks.push(json!({"type": "text", "text": &msg.content}));
                        }
                        for tc in tcs {
                            let input: Value = serde_json::from_str(&tc.arguments).unwrap_or(json!({}));
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": &tc.id,
                                "name": &tc.name,
                                "input": input,
                            }));
                        }
                        msgs.push(json!({"role": "assistant", "content": blocks}));
                    } else {
                        msgs.push(json!({"role": "assistant", "content": &msg.content}));
                    }
                }
                _ => {
                    msgs.push(json!({
                        "role": match msg.role {
                            Role::User => "user",
                            _ => "user",
                        },
                        "content": &msg.content,
                    }));
                }
            }
        }

        let mut body = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "system": system,
            "messages": msgs,
            "stream": stream,
        });

        if !tools.is_empty() {
            body["tools"] = json!(tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            })).collect::<Vec<_>>());
        }

        body
    }

    fn parse_anthropic_response(&self, data: &Value) -> LlmResponse {
        let mut content: Option<String> = None;
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        if let Some(blocks) = data["content"].as_array() {
            for block in blocks {
                match block["type"].as_str() {
                    Some("text") => {
                        content = block["text"].as_str().map(String::from);
                    }
                    Some("tool_use") => {
                        tool_calls.push(ToolCall {
                            id: block["id"].as_str().unwrap_or_default().into(),
                            name: block["name"].as_str().unwrap_or_default().into(),
                            arguments: serde_json::to_string(&block["input"]).unwrap_or_default(),
                        });
                    }
                    _ => {}
                }
            }
        }

        let input_tokens = data["usage"]["input_tokens"].as_u64().unwrap_or(0) as u32;
        let output_tokens = data["usage"]["output_tokens"].as_u64().unwrap_or(0) as u32;

        LlmResponse {
            content,
            tool_calls,
            finish_reason: data["stop_reason"].as_str().map(String::from),
            usage: TokenUsage {
                prompt_tokens: input_tokens,
                completion_tokens: output_tokens,
                total_tokens: input_tokens + output_tokens,
            },
        }
    }
}
