//! The headless gateway's deliberately bounded Chat -> Responses adapter.
//! Upstream error bodies and reasoning events never become client-visible text.
use axum::{
    body::{Body, Bytes},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};

const LIMIT: usize = 16 * 1024 * 1024;

fn invalid(message: &str) -> String {
    message.to_owned()
}

pub(super) fn request(chat: &Value, oauth: bool) -> Result<Value, String> {
    let allowed = [
        "model",
        "messages",
        "stream",
        "stream_options",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "n",
        "user",
    ];
    for (key, value) in chat.as_object().ok_or("Expected an object")? {
        if !allowed.contains(&key.as_str()) && !value.is_null() {
            return Err(invalid("Unsupported Chat Completions parameter"));
        }
    }
    if chat.get("n").is_some_and(|v| !v.is_null() && v != 1) {
        return Err(invalid("Only n=1 is supported"));
    }
    if chat.get("stream").is_some_and(|v| !v.is_boolean()) {
        return Err(invalid("stream must be a boolean"));
    }
    if let Some(options) = chat.get("stream_options").filter(|v| !v.is_null()) {
        let options = options.as_object().ok_or("Invalid stream_options")?;
        if options
            .iter()
            .any(|(k, v)| k != "include_usage" || !v.is_boolean())
        {
            return Err(invalid("Only stream_options.include_usage is supported"));
        }
    }
    let messages = chat["messages"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or("Expected nonempty messages")?;
    let mut input = Vec::new();
    for message in messages {
        let role = message["role"].as_str().ok_or("Message role is required")?;
        let allowed_message = ["role", "content", "tool_calls", "tool_call_id"];
        if message
            .as_object()
            .ok_or("Invalid message")?
            .iter()
            .any(|(k, v)| !allowed_message.contains(&k.as_str()) && !v.is_null())
        {
            return Err(invalid("Unsupported message field"));
        }
        if role == "tool" {
            input.push(json!({"type":"function_call_output", "call_id":message["tool_call_id"].as_str().filter(|v| !v.is_empty()).ok_or("Tool result requires tool_call_id")?,
                "output": message["content"].as_str().ok_or("Tool output must be text")?}));
            continue;
        }
        if !["system", "developer", "user", "assistant"].contains(&role) {
            return Err(invalid("Unsupported message role"));
        }
        let mut content = Vec::new();
        let text_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        match &message["content"] {
            Value::String(text) => {
                if !text.is_empty() {
                    content.push(json!({"type":text_type,"text":text}));
                }
            }
            Value::Null => {}
            Value::Array(parts) => {
                for part in parts {
                    if part["type"] != "text"
                        || part
                            .as_object()
                            .is_none_or(|o| o.keys().any(|k| k != "type" && k != "text"))
                    {
                        return Err(invalid("Only text message content is supported"));
                    }
                    content.push(json!({"type":text_type,"text":part["text"].as_str().ok_or("Invalid text content")?}));
                }
            }
            _ => return Err(invalid("Invalid message content")),
        }
        if !content.is_empty() {
            input.push(json!({"role":role,"content":content}));
        }
        if let Some(calls) = message.get("tool_calls").filter(|v| !v.is_null()) {
            if role != "assistant" {
                return Err(invalid("Only assistant messages can call tools"));
            }
            for call in calls.as_array().ok_or("Invalid tool_calls")? {
                if call["type"] != "function" {
                    return Err(invalid("Only function tools are supported"));
                }
                input.push(json!({"type":"function_call", "call_id":call["id"].as_str().filter(|s| !s.is_empty()).ok_or("Tool call requires id")?,
                    "name":call["function"]["name"].as_str().ok_or("Tool call requires name")?,
                    "arguments":call["function"]["arguments"].as_str().ok_or("Tool arguments must be a JSON string")?}));
            }
        }
    }
    let mut out = json!({"model":chat["model"],"input":input,"stream":true,"store":false});
    if let Some(tools) = chat.get("tools").filter(|v| !v.is_null()) {
        let mut mapped = Vec::new();
        for tool in tools.as_array().ok_or("Invalid tools")? {
            if tool["type"] != "function" {
                return Err(invalid("Only function tools are supported"));
            }
            let function = tool["function"]
                .as_object()
                .ok_or("Invalid function tool")?;
            if function
                .keys()
                .any(|k| !["name", "description", "parameters", "strict"].contains(&k.as_str()))
            {
                return Err(invalid("Unsupported function tool field"));
            }
            if !function
                .get("name")
                .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            {
                return Err(invalid("Function tool requires name"));
            }
            let mut function = function.clone();
            function.insert("type".into(), json!("function"));
            // Chat's default is non-strict; Responses otherwise defaults to strict schemas.
            function.entry("strict").or_insert(json!(false));
            mapped.push(Value::Object(function));
        }
        out["tools"] = json!(mapped);
    }
    if let Some(choice) = chat.get("tool_choice").filter(|v| !v.is_null()) {
        out["tool_choice"] = if [json!("auto"), json!("none"), json!("required")].contains(choice) {
            choice.clone()
        } else if choice["type"] == "function" {
            json!({"type":"function","name":choice["function"]["name"].as_str().ok_or("Invalid tool_choice")?})
        } else {
            return Err(invalid("Invalid tool_choice"));
        };
    }
    for key in ["parallel_tool_calls", "temperature", "top_p", "user"] {
        if let Some(value) = chat.get(key).filter(|v| !v.is_null()) {
            out[key] = value.clone();
        }
    }
    for key in ["frequency_penalty", "presence_penalty"] {
        if chat
            .get(key)
            .is_some_and(|v| !v.is_null() && v.as_f64() != Some(0.0))
        {
            return Err(invalid(
                "Responses does not support frequency/presence penalties",
            ));
        }
    }
    if let Some(limit) = chat
        .get("max_completion_tokens")
        .or_else(|| chat.get("max_tokens"))
        .filter(|v| !v.is_null())
    {
        if !limit.as_u64().is_some_and(|n| n > 0) {
            return Err(invalid("Token limit must be positive"));
        }
        // Codex OAuth rejects output token limits. Do not send an unsupported field.
        // This exception is documented; API-key Responses providers enforce the limit.
        if !oauth {
            out["max_output_tokens"] = limit.clone();
        }
    }
    Ok(out)
}

pub(super) fn models(value: &Value) -> Result<Value, String> {
    let entries = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or("Invalid model list")?;
    let mut data = Vec::new();
    for entry in entries {
        let id = entry
            .get("id")
            .or_else(|| entry.get("slug"))
            .and_then(Value::as_str)
            .ok_or("Invalid model entry")?;
        data.push(
            json!({"id":id,"object":"model","created":entry["created"].as_u64().unwrap_or(0),
            "owned_by":entry["owned_by"].as_str().unwrap_or("upstream")}),
        );
    }
    Ok(json!({"object":"list","data":data}))
}

fn usage(response: &Value) -> Value {
    let u = &response["usage"];
    json!({"prompt_tokens":u["input_tokens"].as_u64().unwrap_or(0),
        "completion_tokens":u["output_tokens"].as_u64().unwrap_or(0),
        "total_tokens":u["total_tokens"].as_u64().unwrap_or(0)})
}

fn completed(response: &Value, model: &str) -> Result<Value, String> {
    if response["status"] != "completed" {
        return Err(invalid("Upstream did not complete the response"));
    }
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut refused = String::new();
    for item in response["output"]
        .as_array()
        .ok_or("Invalid response output")?
    {
        if item["type"] == "function_call" {
            calls.push(json!({"id":item["call_id"],"type":"function","function":{"name":item["name"],"arguments":item["arguments"]}}));
        } else if item["type"] == "message" {
            for part in item["content"].as_array().ok_or("Invalid message output")? {
                if part["type"] == "output_text" {
                    text.push_str(part["text"].as_str().ok_or("Invalid output text")?);
                }
                if part["type"] == "refusal" {
                    refused.push_str(part["refusal"].as_str().ok_or("Invalid refusal")?);
                }
            }
        } else if item["type"] != "reasoning" {
            return Err(invalid("Unsupported upstream output type"));
        }
    }
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut message = json!({"role":"assistant","content":if text.is_empty() { Value::Null } else { json!(text) }});
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    if !refused.is_empty() {
        message["refusal"] = json!(refused);
    }
    let mut result = json!({"id":response["id"],"object":"chat.completion","created":response["created_at"].as_u64().unwrap_or(0),
        "model":response["model"].as_str().unwrap_or(model),"choices":[{"index":0,"message":message,"finish_reason":finish}]});
    if response["usage"].is_object() {
        result["usage"] = usage(response);
    }
    Ok(result)
}

#[derive(Default)]
struct Tool {
    index: usize,
    arguments: String,
}

pub(super) struct Decoder {
    line: Vec<u8>,
    data: Vec<String>,
    event_size: usize,
    pub(super) done: bool,
    pub(super) final_response: Option<Value>,
    model: String,
    id: String,
    created: u64,
    role_sent: bool,
    include_usage: bool,
    tools: BTreeMap<u64, Tool>,
    text: String,
    refusal: String,
}

impl Decoder {
    pub(super) fn new(model: &str, include_usage: bool) -> Self {
        Self {
            line: Vec::new(),
            data: Vec::new(),
            event_size: 0,
            done: false,
            final_response: None,
            model: model.into(),
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            created: chrono::Utc::now().timestamp() as u64,
            role_sent: false,
            include_usage,
            tools: BTreeMap::new(),
            text: String::new(),
            refusal: String::new(),
        }
    }
    fn chunk(&self, delta: Value, finish: Value) -> Value {
        json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,
            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    }
    fn push(&mut self, output: &mut VecDeque<Vec<u8>>, delta: Value) {
        if !self.role_sent {
            output.push_back(sse(&self.chunk(json!({"role":"assistant"}), Value::Null)));
            self.role_sent = true;
        }
        output.push_back(sse(&self.chunk(delta, Value::Null)));
    }
    fn tool(
        &mut self,
        output: &mut VecDeque<Vec<u8>>,
        index: u64,
        item: &Value,
    ) -> Result<(), String> {
        if !self.tools.contains_key(&index) {
            let call_id = item["call_id"].as_str().ok_or("Missing function call ID")?;
            let name = item["name"].as_str().ok_or("Missing function name")?;
            let n = self.tools.len();
            self.tools.insert(
                index,
                Tool {
                    index: n,
                    arguments: String::new(),
                },
            );
            self.push(output,json!({"tool_calls":[{"index":n,"id":call_id,"type":"function","function":{"name":name,"arguments":""}}]}));
        }
        if let Some(arguments) = item["arguments"].as_str() {
            let tool = self.tools.get_mut(&index).unwrap();
            let rest = arguments
                .strip_prefix(&tool.arguments)
                .ok_or("Inconsistent tool argument stream")?
                .to_owned();
            if !rest.is_empty() {
                tool.arguments.push_str(&rest);
                let n = tool.index;
                self.push(
                    output,
                    json!({"tool_calls":[{"index":n,"function":{"arguments":rest}}]}),
                );
            }
        }
        Ok(())
    }
    fn event(&mut self, event: Value, out: &mut VecDeque<Vec<u8>>) -> Result<(), String> {
        if self.done {
            return Ok(());
        }
        match event["type"].as_str().ok_or("Invalid upstream event")? {
            "error" | "response.failed" | "response.incomplete" => {
                return Err(invalid("Upstream did not complete the response"))
            }
            "response.created" => {
                if let Some(id) = event["response"]["id"].as_str() {
                    self.id = id.into();
                }
                if let Some(t) = event["response"]["created_at"].as_u64() {
                    self.created = t;
                }
                if let Some(model) = event["response"]["model"].as_str() {
                    self.model = model.into();
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = event["delta"].as_str().ok_or("Invalid output delta")?;
                if event["type"] == "response.output_text.delta" {
                    if self.text.len() + delta.len() > LIMIT {
                        return Err(invalid("Response exceeds conversion limit"));
                    }
                    self.text.push_str(delta);
                    self.push(out, json!({"content":delta}));
                } else {
                    self.refusal.push_str(delta);
                    self.push(out, json!({"refusal":delta}));
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if event["item"]["type"] == "function_call" {
                    self.tool(
                        out,
                        event["output_index"]
                            .as_u64()
                            .ok_or("Missing output index")?,
                        &event["item"],
                    )?;
                }
            }
            "response.function_call_arguments.delta" => {
                let tool = self
                    .tools
                    .get_mut(
                        &event["output_index"]
                            .as_u64()
                            .ok_or("Missing output index")?,
                    )
                    .ok_or("Tool delta without function call")?;
                let delta = event["delta"].as_str().ok_or("Invalid arguments delta")?;
                if tool.arguments.len() + delta.len() > LIMIT {
                    return Err(invalid("Tool arguments exceed limit"));
                }
                tool.arguments.push_str(delta);
                let n = tool.index;
                self.push(
                    out,
                    json!({"tool_calls":[{"index":n,"function":{"arguments":delta}}]}),
                );
            }
            "response.completed" => {
                let response = &event["response"];
                let final_chat = completed(response, &self.model)?;
                if let Some(text) = final_chat["choices"][0]["message"]["content"].as_str() {
                    let rest = text
                        .strip_prefix(&self.text)
                        .ok_or("Inconsistent text stream")?;
                    if !rest.is_empty() {
                        self.push(out, json!({"content":rest}));
                    }
                } else if !self.text.is_empty() {
                    return Err(invalid("Missing final output text"));
                }
                if let Some(refusal) = final_chat["choices"][0]["message"]["refusal"].as_str() {
                    let rest = refusal
                        .strip_prefix(&self.refusal)
                        .ok_or("Inconsistent refusal stream")?;
                    if !rest.is_empty() {
                        self.push(out, json!({"refusal":rest}));
                    }
                }
                for (index, item) in response["output"].as_array().unwrap().iter().enumerate() {
                    if item["type"] == "function_call" {
                        self.tool(out, index as u64, item)?;
                    }
                }
                self.push(out, json!({}));
                out.push_back(sse(
                    &self.chunk(json!({}), final_chat["choices"][0]["finish_reason"].clone())
                ));
                if self.include_usage && response["usage"].is_object() {
                    out.push_back(sse(&json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,"model":self.model,"choices":[],"usage":usage(response)})));
                }
                out.push_back(b"data: [DONE]\n\n".to_vec());
                self.final_response = Some(final_chat);
                self.done = true;
            }
            _ => {} // Lifecycle, reasoning and annotations contain no chat deltas.
        }
        Ok(())
    }
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Result<VecDeque<Vec<u8>>, String> {
        let mut out = VecDeque::new();
        for byte in bytes {
            if self.done {
                break;
            }
            self.event_size += 1;
            if self.event_size > LIMIT {
                return Err(invalid("Upstream event exceeds limit"));
            }
            if *byte != b'\n' {
                self.line.push(*byte);
                continue;
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            let line = String::from_utf8(std::mem::take(&mut self.line))
                .map_err(|_| invalid("Invalid SSE UTF-8"))?;
            if line.is_empty() {
                let data = self.data.join("\n");
                self.data.clear();
                self.event_size = 0;
                if !data.is_empty() && data != "[DONE]" {
                    self.event(
                        serde_json::from_str(&data)
                            .map_err(|_| invalid("Invalid upstream SSE JSON"))?,
                        &mut out,
                    )?;
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data
                    .push(data.strip_prefix(' ').unwrap_or(data).into());
            }
        }
        Ok(out)
    }
}

fn sse(value: &Value) -> Vec<u8> {
    format!("data: {value}\n\n").into_bytes()
}
fn failed(message: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error":{"type":"api_error","message":message}})),
    )
        .into_response()
}

pub(super) async fn response(
    upstream: reqwest::Response,
    model: String,
    stream: bool,
    include_usage: bool,
) -> Response {
    let content_type = upstream.headers().get(header::CONTENT_TYPE);
    let mut is_sse = content_type.is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    let is_json = content_type.is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    let mut source = upstream.bytes_stream().boxed();
    let mut prefix = Vec::new();
    // Codex can send an SSE body without Content-Type. Inspect only through the
    // first non-whitespace byte, preserving the bytes and streaming backpressure.
    if !is_sse && !is_json {
        loop {
            if let Some(first) = prefix.iter().find(|b: &&u8| !b.is_ascii_whitespace()) {
                is_sse = !matches!(first, b'{' | b'[');
                break;
            }
            match source.next().await {
                Some(Ok(bytes)) if prefix.len() + bytes.len() <= LIMIT => {
                    prefix.extend_from_slice(&bytes)
                }
                Some(Ok(_)) => return failed("Upstream response exceeds limit"),
                Some(Err(_)) => return failed("Upstream stream interrupted"),
                None => return failed("Upstream returned an empty response"),
            }
        }
    }
    let upstream =
        futures_util::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(prefix))]).chain(source);
    if stream && is_sse {
        let state = (
            upstream,
            Decoder::new(&model, include_usage),
            VecDeque::<Vec<u8>>::new(),
        );
        let body = futures_util::stream::try_unfold(
            state,
            |(mut upstream, mut decoder, mut pending)| async move {
                loop {
                    if let Some(bytes) = pending.pop_front() {
                        return Ok::<_, std::io::Error>(Some((
                            bytes,
                            (upstream, decoder, pending),
                        )));
                    }
                    if decoder.done {
                        return Ok(None);
                    }
                    let bytes = upstream
                        .next()
                        .await
                        .ok_or_else(|| {
                            std::io::Error::other("Upstream stream ended before completion")
                        })?
                        .map_err(|_| std::io::Error::other("Upstream stream interrupted"))?;
                    pending = decoder.feed(&bytes).map_err(std::io::Error::other)?;
                }
            },
        );
        return (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Body::from_stream(body),
        )
            .into_response();
    }
    let mut bytes = Vec::new();
    let mut upstream = upstream;
    while let Some(chunk) = upstream.next().await {
        let Ok(chunk) = chunk else {
            return failed("Upstream stream interrupted");
        };
        if bytes.len() + chunk.len() > LIMIT {
            return failed("Upstream response exceeds limit; use streaming");
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut decoder = Decoder::new(&model, include_usage);
    let parsed = if is_sse {
        decoder.feed(&bytes).map(|_| ())
    } else {
        serde_json::from_slice::<Value>(&bytes)
            .map_err(|_| invalid("Invalid upstream JSON"))
            .and_then(|r| {
                decoder.event(
                    json!({"type":"response.completed","response":r}),
                    &mut VecDeque::new(),
                )
            })
    };
    if parsed.is_err() || !decoder.done {
        return failed("Upstream did not complete the response");
    }
    if stream {
        // A provider may ignore stream=true and return a complete JSON response.
        let raw = if is_sse {
            unreachable!()
        } else {
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let mut decoder = Decoder::new(&model, include_usage);
        let mut chunks = VecDeque::new();
        if decoder
            .event(
                json!({"type":"response.completed","response":raw}),
                &mut chunks,
            )
            .is_err()
        {
            return failed("Invalid upstream response");
        }
        return (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            chunks.into_iter().flatten().collect::<Vec<_>>(),
        )
            .into_response();
    }
    Json(decoder.final_response.unwrap()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> Value {
        json!({"model":"fixture","messages":[{"role":"system","content":"Be brief"},{"role":"user","content":"Xin chào"}],"stream":true,"max_tokens":500})
    }
    fn final_text() -> Value {
        json!({"id":"resp_fixture","created_at":1,"model":"fixture","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Xin chào"}]}],"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}})
    }
    fn event(value: Value) -> Vec<u8> {
        sse(&value)
    }
    fn tool_item(arguments: &str) -> Value {
        json!({"type":"function_call","call_id":"call_1","name":"clock","arguments":arguments})
    }

    #[test]
    fn maps_text_roles_limits_and_tool_round_trip() {
        let mut c = chat();
        c["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"clock","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"12:00"})]);
        c["tools"] = json!([{"type":"function","function":{"name":"clock","description":"time","parameters":{"type":"object","properties":{}}}}]);
        c["tool_choice"] = json!({"type":"function","function":{"name":"clock"}});
        let r = request(&c, false).unwrap();
        assert_eq!(r["input"][0]["role"], "system");
        assert_eq!(r["input"][2]["type"], "function_call");
        assert_eq!(
            r["input"][3],
            json!({"type":"function_call_output","call_id":"call_1","output":"12:00"})
        );
        assert_eq!(r["tools"][0]["name"], "clock");
        assert_eq!(r["tools"][0]["strict"], false);
        assert_eq!(r["tool_choice"], json!({"type":"function","name":"clock"}));
        assert_eq!(r["max_output_tokens"], 500);
        assert!(request(&c, true)
            .unwrap()
            .get("max_output_tokens")
            .is_none());
    }

    #[test]
    fn rejects_unsupported_requests_without_silent_content_loss() {
        for (key, value) in [
            ("n", json!(2)),
            ("response_format", json!({"type":"json_object"})),
            ("frequency_penalty", json!(1)),
            ("stream", json!("true")),
            ("stream_options", json!({"unknown":true})),
        ] {
            let mut c = chat();
            c[key] = value;
            assert!(request(&c, false).is_err(), "{key}");
        }
        let mut c = chat();
        c["messages"][1]["content"] = json!([{"type":"image_url","image_url":{"url":"fixture"}}]);
        assert!(request(&c, false).is_err());
        c["messages"] = json!([{"role":"tool","content":"result"}]);
        assert!(request(&c, false).is_err());
    }

    #[test]
    fn normalizes_models_without_leaking_upstream_metadata() {
        assert_eq!(
            models(&json!({"models":[{"slug":"fixture","base_instructions":"private"}]})).unwrap(),
            json!({"object":"list","data":[{"id":"fixture","object":"model","created":0,"owned_by":"upstream"}]})
        );
        assert_eq!(
            models(&json!({"data":[{"id":"native","owned_by":"owner","created":9}]})).unwrap()
                ["data"][0]["created"],
            9
        );
        assert!(models(&json!({"wrong":[]})).is_err());
    }

    #[test]
    fn decodes_fragmented_utf8_crlf_comments_and_multiline_sse() {
        let mut bytes=": heartbeat\r\n\r\nevent: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\r\ndata: \"delta\":\"Xin chào\"}\r\n\r\n".as_bytes().to_vec();
        bytes.extend(event(
            json!({"type":"response.completed","response":final_text()}),
        ));
        let mut decoder = Decoder::new("fixture", true);
        let mut output = Vec::new();
        for byte in bytes {
            output.extend(decoder.feed(&[byte]).unwrap().into_iter().flatten());
        }
        assert!(decoder.done);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Xin chào"));
        assert_eq!(output.matches("Xin chào").count(), 1);
        assert!(output.contains("prompt_tokens"));
        assert!(output.ends_with("data: [DONE]\n\n"));
        assert_eq!(
            decoder.final_response.unwrap()["choices"][0]["message"]["content"],
            "Xin chào"
        );
    }

    #[test]
    fn streams_tool_deltas_once_and_preserves_call_ids() {
        let mut decoder = Decoder::new("fixture", false);
        let mut bytes = Vec::new();
        for e in [
            json!({"type":"response.output_item.added","output_index":1,"item":tool_item("")}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"}"}),
            json!({"type":"response.output_item.done","output_index":1,"item":tool_item("{}")}),
            json!({"type":"response.completed","response":{"id":"resp_tool","status":"completed","output":[{"type":"reasoning"},tool_item("{}")]}}),
        ] {
            bytes.extend(event(e));
        }
        let output = String::from_utf8(
            decoder
                .feed(&bytes)
                .unwrap()
                .into_iter()
                .flatten()
                .collect(),
        )
        .unwrap();
        assert_eq!(output.matches("call_1").count(), 1);
        assert_eq!(output.matches("\"arguments\":\"{\"").count(), 1);
        assert!(!output.contains("\"arguments\":\"{}\""));
        assert!(output.contains("\"finish_reason\":\"tool_calls\""));
        assert_eq!(
            decoder.final_response.unwrap()["choices"][0]["message"]["tool_calls"][0]["id"],
            "call_1"
        );
    }

    #[test]
    fn completion_only_stream_emits_text_and_tools() {
        let mut response = final_text();
        response["output"]
            .as_array_mut()
            .unwrap()
            .push(tool_item("{}"));
        let mut decoder = Decoder::new("fixture", false);
        let output = String::from_utf8(
            decoder
                .feed(&event(
                    json!({"type":"response.completed","response":response}),
                ))
                .unwrap()
                .into_iter()
                .flatten()
                .collect(),
        )
        .unwrap();
        assert!(output.contains("Xin chào") && output.contains("call_1"));
        assert!(!output.contains("prompt_tokens"));
    }

    #[test]
    fn failures_incomplete_malformed_and_missing_completion_never_succeed() {
        for e in [
            json!({"type":"error","message":"private upstream secret"}),
            json!({"type":"response.failed"}),
            json!({"type":"response.incomplete"}),
            json!({"type":"response.completed","response":{"status":"incomplete","output":[]}}),
        ] {
            let mut decoder = Decoder::new("fixture", false);
            let error = decoder.feed(&event(e)).unwrap_err();
            assert!(!error.contains("private"));
            assert!(!decoder.done);
        }
        let mut decoder = Decoder::new("fixture", false);
        assert!(decoder.feed(b"data: invalid\n\n").is_err());
        let mut decoder = Decoder::new("fixture", false);
        assert!(decoder.feed(b"data: [DONE]\n\n").unwrap().is_empty());
        assert!(!decoder.done);
    }

    #[test]
    fn does_not_expose_reasoning_and_maps_refusals() {
        let mut decoder = Decoder::new("fixture", false);
        assert!(decoder
            .feed(&event(
                json!({"type":"response.reasoning_text.delta","delta":"private reasoning"})
            ))
            .unwrap()
            .is_empty());
        let response = json!({"id":"refused","status":"completed","output":[{"type":"reasoning"},{"type":"message","content":[{"type":"refusal","refusal":"Cannot help"}]}]});
        let output = String::from_utf8(
            decoder
                .feed(&event(
                    json!({"type":"response.completed","response":response}),
                ))
                .unwrap()
                .into_iter()
                .flatten()
                .collect(),
        )
        .unwrap();
        assert!(output.contains("Cannot help"));
        assert!(!output.contains("private reasoning"));
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    async fn upstream(
        body: &'static str,
        content_type: &'static str,
    ) -> (reqwest::Response, tokio::task::JoinHandle<()>) {
        use axum::{routing::post, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/responses",
            post(move || async move {
                let mut response = body.into_response();
                if content_type.is_empty() {
                    response.headers_mut().remove(header::CONTENT_TYPE);
                } else {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
                }
                response
            }),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let response = reqwest::Client::new()
            .post(format!("http://{address}/responses"))
            .send()
            .await
            .unwrap();
        (response, task)
    }

    #[tokio::test]
    async fn incomplete_stream_returns_body_error_without_done() {
        let (upstream, task) = upstream(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "text/event-stream",
        )
        .await;
        let response = response(upstream, "fixture".into(), true, false).await;
        assert_eq!(response.status(), 200);
        let mut stream = response.into_body().into_data_stream();
        let mut bytes = Vec::new();
        let mut failed = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("partial"));
        assert!(!text.contains("[DONE]"));
        task.abort();
    }

    #[tokio::test]
    async fn json_response_can_be_returned_as_stream_or_nonstream() {
        const JSON: &str = r#"{"id":"json_response","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}]}"#;
        for stream in [true, false] {
            let (upstream, task) = upstream(JSON, "application/json").await;
            let response = response(upstream, "fixture".into(), stream, false).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), LIMIT)
                .await
                .unwrap();
            if stream {
                assert!(String::from_utf8(bytes.to_vec())
                    .unwrap()
                    .ends_with("data: [DONE]\n\n"));
            } else {
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap()["choices"][0]["message"]
                        ["content"],
                    "hello"
                );
            }
            task.abort();
        }
    }
    #[tokio::test]
    async fn detects_headerless_sse_for_streaming_and_nonstreaming_clients() {
        const SSE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"headerless\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\"}]}]}}\n\n";
        for stream in [true, false] {
            let (upstream, task) = upstream(SSE, "").await;
            assert!(upstream.headers().get(header::CONTENT_TYPE).is_none());
            let response = response(upstream, "fixture".into(), stream, false).await;
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), LIMIT)
                .await
                .unwrap();
            if stream {
                assert!(String::from_utf8(bytes.to_vec())
                    .unwrap()
                    .contains("[DONE]"));
            } else {
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap()["choices"][0]["message"]
                        ["content"],
                    "hello"
                );
            }
            task.abort();
        }
    }
}
