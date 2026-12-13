//! SSE framing and per-wire stream assembly into [`StreamEvent`]s plus the final assistant
//! [`Message`] (upstream `_StreamingCall` + each transport's `normalize_response`).
//!
//! ponytail: no runaway-repetition cut, no stale-stream watchdog beyond the read timeout and no
//! JSON repair of malformed tool arguments (an unparseable argument string after a finish reason is
//! reported as `length`, like upstream's unrepairable case).

use crate::transport::{LlmError, StreamEvent, Transport};
use crate::wire::py_json;
use crate::{Message, wire};
use serde_json::{Map, Value, json};

/// One SSE event (`event:` name and joined `data:` lines).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Incremental `text/event-stream` parser (WHATWG framing; CR, LF and CRLF line ends).
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    pending_cr: bool,
    cur: SseEvent,
    has_data: bool,
}

impl SseParser {
    /// Feed raw bytes; complete events are appended to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<SseEvent>) {
        for &b in bytes {
            if self.pending_cr {
                self.pending_cr = false;
                if b == b'\n' {
                    continue;
                }
            }
            match b {
                b'\n' => self.end_line(out),
                b'\r' => {
                    self.pending_cr = true;
                    self.end_line(out);
                }
                _ => self.line.push(b),
            }
        }
    }

    /// Flush an unterminated trailing event at EOF.
    pub fn finish(&mut self, out: &mut Vec<SseEvent>) {
        if !self.line.is_empty() {
            self.end_line(out);
        }
        self.end_line(out);
    }

    fn end_line(&mut self, out: &mut Vec<SseEvent>) {
        if self.line.is_empty() {
            if self.has_data || !self.cur.event.is_empty() {
                out.push(std::mem::take(&mut self.cur));
            }
            self.has_data = false;
            return;
        }
        let line = String::from_utf8_lossy(&self.line).into_owned();
        self.line.clear();
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f.to_string(), v.strip_prefix(' ').unwrap_or(v).to_string()),
            None => (line, String::new()),
        };
        match field.as_str() {
            "event" => self.cur.event = value,
            "data" => {
                if self.has_data {
                    self.cur.data.push('\n');
                }
                self.cur.data.push_str(&value);
                self.has_data = true;
            }
            _ => {}
        }
    }
}

/// `normalize_finish_reason`: fold wire spellings onto the OpenAI vocabulary.
pub fn normalize_finish_reason(raw: &str) -> String {
    let l = raw.to_ascii_lowercase();
    match l.as_str() {
        "max_tokens" => "length".into(),
        "end" => "stop".into(),
        "function_call" => "tool_calls".into(),
        _ => l,
    }
}

/// Anthropic `stop_reason` → OpenAI `finish_reason` (unknown → `stop`).
pub fn anthropic_finish_reason(stop: Option<&str>) -> &'static str {
    match stop {
        Some("tool_use") => "tool_calls",
        Some("max_tokens" | "model_context_window_exceeded") => "length",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

fn status_from(v: &Value) -> Option<u16> {
    let n = match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }?;
    (100..600).contains(&n).then_some(n as u16)
}

fn stream_error(payload: &Value) -> LlmError {
    let err = payload.get("error").unwrap_or(payload);
    let status = ["status", "status_code", "code"]
        .iter()
        .find_map(|k| err.get(*k).and_then(status_from));
    LlmError::ProviderStream {
        status,
        body: payload.to_string(),
    }
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.as_str()),
                _ => p.get("text").and_then(Value::as_str),
            })
            .collect(),
        _ => String::new(),
    }
}

/// Bracket-balance scan (strings respected): the call's argument JSON has structurally closed.
fn args_closed(s: &str) -> bool {
    let (mut depth, mut in_str, mut esc, mut started) = (0i64, false, false, false);
    for c in s.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
        } else if c == '{' || c == '[' {
            depth += 1;
            started = true;
        } else if c == '}' || c == ']' {
            depth -= 1;
        }
    }
    started && depth == 0 && !in_str
}

#[derive(Default)]
struct ToolSlot {
    id: String,
    name: String,
    args: String,
    extra_content: Option<Value>,
    thought_signature: Option<String>,
}

/// Chat Completions chunk assembly.
#[derive(Default)]
pub struct ChatAcc {
    content: String,
    reasoning: String,
    refusal: String,
    details: Vec<Value>,
    slots: Vec<ToolSlot>,
    last_id_at: std::collections::HashMap<u64, String>,
    active_slot: std::collections::HashMap<u64, usize>,
    finish: Option<String>,
    usage: Option<Value>,
    saw_content: bool,
}

impl ChatAcc {
    fn slot_for(&mut self, raw: u64, id: &str, name: Option<&str>) -> usize {
        let cur = *self.active_slot.entry(raw).or_insert(usize::MAX);
        let mut slot = if cur == usize::MAX {
            self.slots.len()
        } else {
            cur
        };
        if cur != usize::MAX && !id.is_empty() && self.last_id_at.get(&raw).is_some_and(|l| l != id)
        {
            let starts_new = match name.filter(|n| !n.is_empty()) {
                None => false,
                Some(n) => n != self.slots[cur].name || args_closed(&self.slots[cur].args),
            };
            if starts_new {
                slot = self.slots.len();
            }
        }
        if slot == self.slots.len() {
            self.slots.push(ToolSlot::default());
        }
        self.active_slot.insert(raw, slot);
        if !id.is_empty() {
            self.last_id_at.insert(raw, id.to_string());
        }
        slot
    }

    fn chunk(&mut self, c: &Value, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        if c.get("error").is_some_and(|e| !e.is_null()) {
            return Err(stream_error(c));
        }
        if let Some(u) = c.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(u.clone());
        }
        let Some(choice) = c
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            if c.get("error_type").is_some_and(|v| !v.is_null())
                || c.get("error_message").is_some_and(|v| !v.is_null())
            {
                let code = c.get("error_type").cloned().unwrap_or(Value::Null);
                let status = status_from(&code);
                return Err(LlmError::ProviderStream {
                    status,
                    body: json!({"error": {"code": code, "message": c.get("error_message")}})
                        .to_string(),
                });
            }
            if matches!(c.get("lastOne"), Some(Value::Bool(true)))
                || c.get("lastOne") == Some(&json!(1))
                || c.get("lastOne") == Some(&json!("true"))
            {
                self.finish.get_or_insert_with(|| "stop".into());
            }
            return Ok(());
        };
        match choice.get("finish_reason") {
            Some(Value::String(s)) if !s.is_empty() => {
                self.finish = Some(normalize_finish_reason(s))
            }
            Some(Value::Number(n)) => self.finish = Some(n.to_string()),
            _ => {}
        }
        let empty = Value::Null;
        let delta = choice
            .get("delta")
            .or_else(|| choice.get("message"))
            .unwrap_or(&empty);
        let reasoning = ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|k| {
                delta
                    .get(*k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        if !reasoning.is_empty() {
            self.reasoning.push_str(reasoning);
        }
        let mut detail_text = String::new();
        for d in delta
            .get("reasoning_details")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let key = match d.get("type").and_then(Value::as_str) {
                Some("reasoning.text") => Some("text"),
                Some("reasoning.summary") => Some("summary"),
                _ => None,
            };
            if let Some(k) = key
                && let Some(t) = d.get(k).and_then(Value::as_str)
            {
                detail_text.push_str(t);
                if let Some(last) = self
                    .details
                    .last_mut()
                    .filter(|l| l.get("type") == d.get("type"))
                {
                    match last.get_mut(k) {
                        Some(Value::String(cur)) => cur.push_str(t),
                        _ => last[k] = t.into(),
                    }
                    for b in ["signature", "id", "format", "index"] {
                        if last.get(b).is_none_or(|v| v.is_null() || v == "")
                            && d.get(b).is_some_and(|v| !v.is_null() && v != "")
                        {
                            last[b] = d[b].clone();
                        }
                    }
                    continue;
                }
            }
            if d.is_object() {
                self.details.push(d.clone());
            }
        }
        let shown = if detail_text.is_empty() {
            reasoning.to_string()
        } else {
            detail_text
        };
        if !shown.is_empty() {
            out.push(StreamEvent::ReasoningDelta(shown));
        }
        if let Some(r) = delta.get("refusal").and_then(Value::as_str) {
            self.refusal.push_str(r);
        }
        if let Some(c) = delta.get("content") {
            let t = text_of(c);
            if !t.is_empty() {
                self.saw_content = true;
                self.content.push_str(&t);
                out.push(StreamEvent::TextDelta(t));
            }
        }
        for tc in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let raw = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
            let id = match tc.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let f = tc.get("function");
            let name = f.and_then(|f| f.get("name")).and_then(Value::as_str);
            let slot = self.slot_for(raw, &id, name);
            let s = &mut self.slots[slot];
            if !id.is_empty() {
                s.id = id.clone();
            }
            let mut new_name = None;
            if let Some(n) = name.filter(|n| !n.is_empty()) {
                if s.name.is_empty() {
                    new_name = Some(n.to_string());
                }
                s.name = n.to_string();
            }
            let args = f
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");
            s.args.push_str(args);
            if let Some(sig) = f
                .and_then(|f| f.get("thought_signature"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                s.thought_signature = Some(sig.into());
            }
            if let Some(x) = tc.get("extra_content").filter(|x| !x.is_null()) {
                s.extra_content = Some(x.clone());
            }
            out.push(StreamEvent::ToolCallDelta {
                index: slot,
                id: (!id.is_empty()).then_some(id),
                name: new_name,
                arguments: args.into(),
            });
        }
        Ok(())
    }

    fn finish(self) -> Result<(Message, Option<String>), LlmError> {
        let ChatAcc {
            content,
            reasoning,
            refusal,
            details,
            slots,
            finish,
            usage,
            ..
        } = self;
        if finish.is_none()
            && content.is_empty()
            && reasoning.is_empty()
            && refusal.is_empty()
            && slots.is_empty()
        {
            return Err(LlmError::EmptyStream(
                "Provider returned an empty stream with no finish_reason (possible upstream error or malformed SSE response).".into(),
            ));
        }
        let mut truncated = false;
        let mut calls = Vec::new();
        for s in &slots {
            let a = s.args.trim();
            if a.is_empty() {
                truncated |= finish.is_none();
            } else if serde_json::from_str::<Value>(a).is_err() {
                truncated = true;
            }
            let mut f = json!({"name": s.name, "arguments": s.args});
            if let Some(sig) = &s.thought_signature {
                f["thought_signature"] = sig.clone().into();
            }
            let mut tc = json!({"id": s.id, "type": "function", "function": f});
            if let Some(x) = &s.extra_content {
                tc["extra_content"] = x.clone();
            }
            calls.push(tc);
        }
        // A drop (no finish_reason) is a partial turn: `None` tells the loop it was not completed.
        let finish = if finish.is_none() && (truncated || usage.is_none()) {
            None
        } else if truncated {
            Some("length".to_string())
        } else {
            Some(finish.unwrap_or_else(|| "stop".into()))
        };
        if let Some(e) = provider_error_in_text(&content) {
            return Err(e);
        }
        let mut msg = Message {
            role: "assistant".into(),
            ..Default::default()
        };
        let mut finish = finish;
        let mut content = (!content.is_empty()).then_some(content);
        if !refusal.trim().is_empty() {
            msg.extra.insert("refusal".into(), refusal.clone().into());
            if content.as_deref().is_none_or(|c| c.trim().is_empty()) && calls.is_empty() {
                content = Some(refusal);
                if finish.as_deref().is_none_or(|f| f == "stop") {
                    finish = Some("content_filter".into());
                }
            }
        }
        msg.content = content.map(Value::String);
        msg.tool_calls = (!calls.is_empty()).then_some(calls);
        msg.reasoning_content = (!reasoning.is_empty()).then_some(reasoning);
        msg.reasoning_details = (!details.is_empty()).then_some(Value::Array(details));
        Ok((msg, finish))
    }
}

/// `_provider_stream_error_from_text`: a 2xx stream whose "content" is an SSE/JSON error payload.
fn provider_error_in_text(content: &str) -> Option<LlmError> {
    let t = content.trim();
    if !(t.starts_with('{') || t.starts_with("data:") || t.starts_with("event:")) {
        return None;
    }
    let mut events = Vec::new();
    let mut p = SseParser::default();
    p.feed(t.as_bytes(), &mut events);
    p.finish(&mut events);
    let candidates: Vec<String> = if t.starts_with('{') {
        vec![t.to_string()]
    } else {
        events.into_iter().map(|e| e.data).collect()
    };
    candidates
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| {
            v.get("error")
                .is_some_and(|e| e.is_object() || e.is_string())
        })
        .map(|v| stream_error(&v))
}

/// Anthropic Messages event assembly.
#[derive(Default)]
pub struct AnthropicAcc {
    blocks: Vec<Value>,
    json_parts: Vec<String>,
    tool_ordinal: Vec<Option<usize>>,
    n_tools: usize,
    stop_reason: Option<String>,
    usage: Map<String, Value>,
    stop_details: Option<Value>,
}

impl AnthropicAcc {
    fn event(&mut self, v: &Value, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => return Err(stream_error(v)),
            "message_start" => {
                if let Some(Value::Object(u)) = v.get("message").and_then(|m| m.get("usage")) {
                    self.usage.extend(u.clone());
                }
            }
            "content_block_start" => {
                let i = v
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(self.blocks.len() as u64) as usize;
                while self.blocks.len() <= i {
                    self.blocks.push(Value::Null);
                    self.json_parts.push(String::new());
                    self.tool_ordinal.push(None);
                }
                let b = v
                    .get("content_block")
                    .filter(|b| b.is_object())
                    .cloned()
                    .unwrap_or(Value::Null);
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    self.tool_ordinal[i] = Some(self.n_tools);
                    out.push(StreamEvent::ToolCallDelta {
                        index: self.n_tools,
                        id: b.get("id").and_then(Value::as_str).map(str::to_owned),
                        name: b.get("name").and_then(Value::as_str).map(str::to_owned),
                        arguments: String::new(),
                    });
                    self.n_tools += 1;
                }
                if let Some(t) = b
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    out.push(StreamEvent::TextDelta(t.into()));
                }
                self.blocks[i] = b;
            }
            "content_block_delta" => {
                let i = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let Some(b) = self.blocks.get_mut(i) else {
                    return Ok(());
                };
                let d = v.get("delta").cloned().unwrap_or(Value::Null);
                // In place: amortized linear, not a copy of the whole block per chunk.
                let append = |b: &mut Value, k: &str, s: &str| match b.get_mut(k) {
                    Some(Value::String(cur)) => cur.push_str(s),
                    _ => b[k] = s.into(),
                };
                match d.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let t = d.get("text").and_then(Value::as_str).unwrap_or("");
                        append(b, "text", t);
                        out.push(StreamEvent::TextDelta(t.into()));
                    }
                    "thinking_delta" => {
                        let t = d.get("thinking").and_then(Value::as_str).unwrap_or("");
                        append(b, "thinking", t);
                        out.push(StreamEvent::ReasoningDelta(t.into()));
                    }
                    "signature_delta" => append(
                        b,
                        "signature",
                        d.get("signature").and_then(Value::as_str).unwrap_or(""),
                    ),
                    "citations_delta" => {
                        if let Some(c) = d.get("citation") {
                            match b.get_mut("citations").and_then(Value::as_array_mut) {
                                Some(a) => a.push(c.clone()),
                                None => b["citations"] = json!([c]),
                            }
                        }
                    }
                    "input_json_delta" => {
                        let p = d.get("partial_json").and_then(Value::as_str).unwrap_or("");
                        self.json_parts[i].push_str(p);
                        if let Some(n) = self.tool_ordinal[i] {
                            out.push(StreamEvent::ToolCallDelta {
                                index: n,
                                id: None,
                                name: None,
                                arguments: p.into(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let i = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(b) = self.blocks.get_mut(i)
                    && b.get("type").and_then(Value::as_str) == Some("tool_use")
                    && !self.json_parts[i].trim().is_empty()
                {
                    b["input"] =
                        serde_json::from_str(&self.json_parts[i]).unwrap_or_else(|_| json!({}));
                }
            }
            "message_delta" => {
                if let Some(s) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(s.into());
                }
                if let Some(sd) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_details"))
                    .filter(|s| !s.is_null())
                {
                    self.stop_details = Some(sd.clone());
                }
                if let Some(Value::Object(u)) = v.get("usage") {
                    for (k, x) in u {
                        if !x.is_null() {
                            self.usage.insert(k.clone(), x.clone());
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// From a complete (non-streamed) Messages response.
    fn from_message(m: &Value) -> Self {
        let blocks: Vec<Value> = m
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        AnthropicAcc {
            json_parts: vec![String::new(); blocks.len()],
            tool_ordinal: vec![None; blocks.len()],
            blocks,
            stop_reason: m
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            usage: m
                .get("usage")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            stop_details: m.get("stop_details").filter(|s| !s.is_null()).cloned(),
            n_tools: 0,
        }
    }

    fn finish(self) -> Result<(Message, Option<String>), LlmError> {
        let blocks: Vec<Value> = self.blocks.into_iter().filter(|b| !b.is_null()).collect();
        if blocks.is_empty() && self.stop_reason.is_none() {
            return Err(LlmError::EmptyStream(
                "Provider returned an empty stream with no stop_reason (possible upstream error or malformed event stream).".into(),
            ));
        }
        if self.stop_reason.is_none()
            && blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        {
            return Err(LlmError::EmptyStream(
                "Stream ended with no stop_reason while a tool_use block was still incomplete; treating as a mid-tool-call stream drop (#80498).".into(),
            ));
        }
        let (mut texts, mut thinking, mut details, mut calls, mut ordered) =
            (vec![], vec![], vec![], vec![], vec![]);
        for b in &blocks {
            let clean = wire::anthropic::sanitize_replay(b);
            let t = b.get("type").and_then(Value::as_str).unwrap_or("");
            match t {
                "text" => texts.push(b.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                "thinking" | "redacted_thinking" => {
                    if t == "thinking" {
                        thinking.push(b.get("thinking").and_then(Value::as_str).unwrap_or("").to_string());
                    }
                    details.push(clean.clone().unwrap_or_else(|| b.clone()));
                }
                "tool_use" => calls.push(json!({"id": b.get("id"), "type": "function", "function": {
                    "name": b.get("name"), "arguments": py_json(b.get("input").unwrap_or(&json!({})))}})),
                _ => {}
            }
            if let Some(c) = clean {
                ordered.push(c);
            }
        }
        let mut msg = Message {
            role: "assistant".into(),
            ..Default::default()
        };
        msg.content = (!texts.is_empty()).then(|| Value::String(texts.join("\n")));
        msg.reasoning = (!thinking.is_empty()).then(|| thinking.join("\n\n"));
        let signed = ordered.iter().any(|b| {
            matches!(
                b.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            ) && (b.get("signature").is_some_and(|s| s != "")
                || b.get("data").is_some_and(|s| s != ""))
        });
        if signed
            && ordered
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        {
            msg.extra
                .insert("anthropic_content_blocks".into(), Value::Array(ordered));
        }
        msg.reasoning_details = (!details.is_empty()).then_some(Value::Array(details));
        msg.tool_calls = (!calls.is_empty()).then_some(calls);
        if let Some(sd) = self.stop_details {
            msg.extra.insert("stop_details".into(), sd);
        }
        Ok((
            msg,
            Some(anthropic_finish_reason(self.stop_reason.as_deref()).into()),
        ))
    }
}

/// Responses API event assembly.
pub struct ResponsesAcc {
    items: std::collections::BTreeMap<u64, Value>,
    call_slot: std::collections::HashMap<u64, usize>,
    final_response: Option<Value>,
    output_text: String,
    issuer_kind: String,
    issuer_model: String,
    offered: Vec<String>,
}

impl ResponsesAcc {
    /// `issuer_*` stamp captured reasoning items; `offered` = tool names sent (alias reversal).
    pub fn new(issuer_kind: String, issuer_model: String, offered: Vec<String>) -> Self {
        ResponsesAcc {
            items: Default::default(),
            call_slot: Default::default(),
            final_response: None,
            output_text: String::new(),
            issuer_kind,
            issuer_model,
            offered,
        }
    }

    fn event(&mut self, v: &Value, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let idx = v.get("output_index").and_then(Value::as_u64).unwrap_or(0);
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => return Err(stream_error(v)),
            "response.failed" => {
                let r = v.get("response").cloned().unwrap_or(Value::Null);
                return Err(LlmError::ProviderStream {
                    status: None,
                    body: format_error(r.get("error"), "failed"),
                });
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let d = v.get("delta").and_then(Value::as_str).unwrap_or("");
                self.output_text.push_str(d);
                out.push(StreamEvent::TextDelta(d.into()));
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                out.push(StreamEvent::ReasoningDelta(
                    v.get("delta").and_then(Value::as_str).unwrap_or("").into(),
                ));
            }
            "response.output_item.added" => {
                let item = v.get("item").cloned().unwrap_or(Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let slot = self.call_slot.len();
                    self.call_slot.insert(idx, slot);
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .map(|n| self.unalias(n));
                    out.push(StreamEvent::ToolCallDelta {
                        index: slot,
                        id: item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        name,
                        arguments: String::new(),
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(&slot) = self.call_slot.get(&idx) {
                    out.push(StreamEvent::ToolCallDelta {
                        index: slot,
                        id: None,
                        name: None,
                        arguments: v.get("delta").and_then(Value::as_str).unwrap_or("").into(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    self.items.insert(idx, item.clone());
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                self.final_response = v.get("response").filter(|r| r.is_object()).cloned();
            }
            _ => {}
        }
        Ok(())
    }

    fn unalias(&self, name: &str) -> String {
        if self.offered.iter().any(|o| o == name) {
            return name.to_string();
        }
        let Some(rest) = name.strip_prefix("hermes_") else {
            return name.to_string();
        };
        let base = match rest.rsplit_once('_') {
            Some((b, n)) if n.parse::<u32>().is_ok() && !self.offered.iter().any(|o| o == rest) => {
                b
            }
            _ => rest,
        };
        if self.offered.iter().any(|o| o == base) {
            base.to_string()
        } else {
            name.to_string()
        }
    }

    fn finish(self, usage_out: &mut Option<Value>) -> Result<(Message, Option<String>), LlmError> {
        let mut resp = self
            .final_response
            .clone()
            .unwrap_or_else(|| json!({"status": "completed"}));
        let collected: Vec<Value> = self.items.values().cloned().collect();
        if resp
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
            && !collected.is_empty()
        {
            resp["output"] = Value::Array(collected);
        }
        if resp.get("output_text").is_none() && !self.output_text.is_empty() {
            resp["output_text"] = self.output_text.clone().into();
        }
        if self.final_response.is_none()
            && resp.get("output").is_none()
            && self.output_text.is_empty()
        {
            return Err(LlmError::EmptyStream(
                "Responses stream ended without a terminal response event".into(),
            ));
        }
        *usage_out = resp.get("usage").filter(|u| u.is_object()).cloned();
        let (mut msg, finish) =
            normalize_responses(&resp, &self.issuer_kind, &self.issuer_model, true)?;
        if let Some(calls) = msg.tool_calls.as_mut() {
            for c in calls {
                let n = c["function"]["name"].as_str().unwrap_or("").to_string();
                c["function"]["name"] = self.unalias(&n).into();
            }
        }
        Ok((msg, Some(finish)))
    }
}

fn format_error(err: Option<&Value>, status: &str) -> String {
    let field = |k: &str| {
        err.and_then(|e| e.get(k))
            .map(crate::effort::py_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let (code, message) = (field("code"), field("message"));
    if !code.is_empty() && !message.is_empty() {
        format!("{code}: {message}")
    } else if !message.is_empty() {
        message
    } else if !code.is_empty() {
        code
    } else if let Some(e) = err.filter(|e| !e.is_null()) {
        e.to_string()
    } else {
        format!("Responses API returned status '{status}'")
    }
}

fn lower(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn leaked_tool_call_text(text: &str) -> bool {
    let leak = regex::Regex::new(r"(?i)(?:^|[\s>|])to=functions\.[A-Za-z_][\w.]*").unwrap();
    if leak.is_match(text) {
        return true;
    }
    let shell = regex::Regex::new(
        r#"(?:^|\n)\s*\{\s*"cmd"\s*:\s*"(?:\\.|[^"\\])*"(?:\s*,\s*"[A-Za-z_][\w-]*"\s*:\s*(?:"(?:\\.|[^"\\])*"|true|false|null|-?\d+(?:\.\d+)?))*\s*\}\s*$"#,
    )
    .unwrap();
    let Some(m) = shell.find(text) else {
        return false;
    };
    let Some(last) = text[..m.start()].trim().lines().last() else {
        return false;
    };
    let verbs = r"creat(?:e|ing)|writ(?:e|ing)|runn?(?:ing)?|execut(?:e|ing)|check(?:ing)?|verif(?:y|ying)|updat(?:e|ing)|install(?:ing)?|edit(?:ing)?|mak(?:e|ing)";
    let leadin = regex::Regex::new(&format!(
        r"(?i)^(?:(?:next|first|then|okay|ok|alright)\b[\s,—–-]*)?(?:sure,\s*)?(?:now\s+)?(?:let\s+me\s+|i(?:'|’)?ll\s+|i\s+will\s+|i(?:'|’)?m\s+|i\s+am\s+)?(?:{verbs})\b"
    ))
    .unwrap();
    leadin.is_match(last.trim())
}

fn derive_fc_id(call_id: &str, item_id: Option<&str>) -> String {
    if let Some(i) = item_id.map(str::trim).filter(|i| i.starts_with("fc_")) {
        return i.to_string();
    }
    let source = call_id.trim();
    let sanitized: String = source
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    for c in [source, sanitized.as_str()] {
        if c.starts_with("fc_") {
            return c.to_string();
        }
        if let Some(rest) = c.strip_prefix("call_").filter(|r| !r.is_empty()) {
            return format!("fc_{rest}");
        }
    }
    if !sanitized.is_empty() {
        return format!("fc_{}", sanitized.chars().take(48).collect::<String>());
    }
    use sha2::Digest;
    let seed = if source.is_empty() {
        item_id.unwrap_or("").to_string()
    } else {
        source.to_string()
    };
    let seed = if seed.is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        seed
    };
    // upstream uses sha1; any stable 24-hex digest satisfies the API's `fc_` id contract.
    let h: String = sha2::Sha256::digest(seed.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("fc_{}", &h[..24])
}

/// `_normalize_codex_response` → `(assistant message, finish_reason)`.
pub fn normalize_responses(
    resp: &Value,
    issuer_kind: &str,
    issuer_model: &str,
    recover_leak: bool,
) -> Result<(Message, String), LlmError> {
    const INCOMPLETE: &[&str] = &["queued", "in_progress", "incomplete"];
    const SERVER_SIDE: &[&str] = &[
        "web_search_call",
        "file_search_call",
        "code_interpreter_call",
        "image_generation_call",
        "computer_call",
        "local_shell_call",
        "mcp_call",
    ];
    let status = lower(resp.get("status"));
    let incomplete_reason =
        lower(resp.get("incomplete_details").and_then(|d| d.get("reason"))).unwrap_or_default();
    let content_filter =
        status.as_deref() == Some("incomplete") && incomplete_reason == "content_filter";
    let mut output = resp
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let out_text = resp
        .get("output_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    if output.is_empty() {
        let content = if !out_text.trim().is_empty() {
            json!([{"type": "output_text", "text": out_text}])
        } else if content_filter {
            json!([])
        } else {
            return Err(LlmError::EmptyStream(
                "Responses API returned no output items".into(),
            ));
        };
        output = vec![
            json!({"type": "message", "role": "assistant", "status": "completed", "content": content}),
        ];
    }
    if matches!(status.as_deref(), Some("failed" | "cancelled")) {
        return Err(LlmError::ProviderStream {
            status: None,
            body: format_error(resp.get("error"), status.as_deref().unwrap_or("")),
        });
    }
    let st = status.as_deref().unwrap_or("");
    let mut has_incomplete = INCOMPLETE.contains(&st);
    let mut saw_streaming = st == "queued" || st == "in_progress";
    let (mut commentary, mut final_phase, mut saw_reasoning) = (false, false, false);
    let (
        mut content_parts,
        mut reasoning_parts,
        mut tool_calls,
        mut reasoning_raw,
        mut message_raw,
    ) = (vec![], vec![], vec![], vec![], vec![]);
    for (i, item) in output.iter().enumerate() {
        let t = item.get("type").and_then(Value::as_str).unwrap_or("");
        let item_status = lower(item.get("status"));
        if item_status
            .as_deref()
            .is_some_and(|s| INCOMPLETE.contains(&s))
            && !SERVER_SIDE.contains(&t)
        {
            has_incomplete = true;
            saw_streaming = true;
        }
        match t {
            "message" => {
                let phase = lower(item.get("phase"));
                let is_comm = matches!(phase.as_deref(), Some("commentary" | "analysis"));
                commentary |= is_comm;
                final_phase |= matches!(phase.as_deref(), Some("final_answer" | "final"));
                let parts: Vec<Value> = item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|p| {
                        let pt = p.get("type").and_then(Value::as_str).unwrap_or("");
                        let text = if pt == "refusal" {
                            p.get("refusal")
                        } else if pt == "output_text" || pt == "text" {
                            p.get("text")
                        } else {
                            None
                        };
                        text.and_then(Value::as_str)
                            .map(|t| json!({"type": "output_text", "text": t}))
                    })
                    .collect();
                if !parts.iter().any(|p| p["text"] != "") {
                    continue;
                }
                let joined: String = parts.iter().filter_map(|p| p["text"].as_str()).collect();
                let joined = joined.trim();
                if !joined.is_empty() {
                    if is_comm {
                        reasoning_parts.push(joined.to_string())
                    } else {
                        content_parts.push(joined.to_string())
                    }
                }
                let ms = item_status
                    .as_deref()
                    .filter(|s| ["completed", "incomplete", "in_progress"].contains(s))
                    .unwrap_or("completed");
                let mut raw =
                    json!({"type": "message", "role": "assistant", "status": ms, "content": parts});
                if let Some(id) = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    raw["id"] = id.into();
                }
                if let Some(p) = phase {
                    raw["phase"] = p.into();
                }
                raw["_codex_output_index"] = json!(i);
                message_raw.push(raw);
            }
            "reasoning" | "compaction" => {
                if t == "reasoning" {
                    saw_reasoning = true;
                    let chunks: Vec<String> = item
                        .get("summary")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::to_owned))
                        .collect();
                    let text = if chunks.is_empty() {
                        item.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    } else {
                        chunks.join("\n").trim().to_string()
                    };
                    if !text.is_empty() {
                        reasoning_parts.push(text);
                    }
                }
                let Some(enc) = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|e| !e.is_empty())
                else {
                    continue;
                };
                let mut raw = json!({"type": t, "encrypted_content": enc});
                if !issuer_kind.is_empty() {
                    raw["_issuer_kind"] = issuer_kind.into();
                }
                if !issuer_model.is_empty() {
                    raw["_issuer_model"] = issuer_model.into();
                }
                if t == "reasoning" {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    if id.starts_with("rs_tmp_") {
                        continue;
                    }
                    if !id.is_empty() {
                        raw["id"] = id.into();
                    }
                    if let Some(s) = item.get("summary").and_then(Value::as_array) {
                        raw["summary"] = s
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .map(|t| json!({"type": "summary_text", "text": t}))
                            .collect();
                    }
                }
                raw["_codex_output_index"] = json!(i);
                reasoning_raw.push(raw);
            }
            "custom_tool_call" | "function_call"
                if !(t == "function_call"
                    && item_status
                        .as_deref()
                        .is_some_and(|s| INCOMPLETE.contains(&s))) =>
            {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let args = match item.get(if t == "function_call" {
                    "arguments"
                } else {
                    "input"
                }) {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => "{}".into(),
                };
                let item_id = item.get("id").and_then(Value::as_str);
                let (emb_call, _) = wire::responses::split_tool_id(item.get("id"));
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .or(emb_call)
                    .unwrap_or_else(|| {
                        wire::responses::deterministic_call_id(name, &args, tool_calls.len())
                    });
                let call_id = call_id.trim().to_string();
                tool_calls.push(json!({"id": call_id, "call_id": call_id, "response_item_id": derive_fc_id(&call_id, item_id),
                    "_codex_output_index": i, "type": "function", "function": {"name": name, "arguments": args}}));
            }
            _ => {}
        }
    }
    let mut final_text = content_parts.join("\n").trim().to_string();
    if final_text.is_empty() && (final_phase || !commentary) {
        final_text = out_text.trim().to_string();
    }
    let leaked = recover_leak
        && !final_text.is_empty()
        && tool_calls.is_empty()
        && leaked_tool_call_text(&final_text);
    if leaked {
        tracing::warn!(
            "Codex response contains leaked tool-call text in assistant content (no structured function_call items)."
        );
        final_text.clear();
    }
    if issuer_kind == "xai_responses"
        && final_text.is_empty()
        && tool_calls.is_empty()
        && !reasoning_parts.is_empty()
    {
        let joined = reasoning_parts.join("\n\n");
        if let Some(m) = joined.rfind("<response>") {
            let tail = &joined[m + "<response>".len()..];
            let salvaged = tail
                .split("</response>")
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !salvaged.is_empty() {
                final_text = salvaged;
                let prefix = joined[..m].trim().to_string();
                reasoning_parts = if prefix.is_empty() {
                    vec![]
                } else {
                    vec![prefix]
                };
            }
        }
    }
    let reasoning_only =
        (!reasoning_raw.is_empty() || !reasoning_parts.is_empty() || saw_reasoning)
            && final_text.is_empty();
    let trusted = st == "completed" && !["codex_backend", "xai_responses"].contains(&issuer_kind);
    let finish = if !tool_calls.is_empty() {
        "tool_calls"
    } else if content_filter {
        "content_filter"
    } else if leaked
        || saw_streaming
        || ((has_incomplete || commentary) && !final_phase)
        || (reasoning_only && !trusted)
    {
        "incomplete"
    } else {
        "stop"
    };
    let mut msg = Message {
        role: "assistant".into(),
        content: Some(Value::String(final_text)),
        ..Default::default()
    };
    msg.tool_calls = (!tool_calls.is_empty()).then_some(tool_calls);
    let r = reasoning_parts.join("\n\n");
    msg.reasoning = (!r.trim().is_empty()).then(|| r.trim().to_string());
    if !reasoning_raw.is_empty() {
        msg.extra
            .insert("codex_reasoning_items".into(), Value::Array(reasoning_raw));
    }
    if !leaked && !message_raw.is_empty() {
        msg.extra
            .insert("codex_message_items".into(), Value::Array(message_raw));
    }
    Ok((msg, finish.into()))
}

/// Per-wire assembler: SSE events in, normalized events and the final message out.
pub enum Assembler {
    Chat(ChatAcc),
    Anthropic(AnthropicAcc),
    Responses(Box<ResponsesAcc>),
}

impl Assembler {
    /// Fresh assembler for `transport`.
    pub fn new(transport: Transport, responses: Option<ResponsesAcc>) -> Self {
        match transport {
            Transport::ChatCompletions => Assembler::Chat(ChatAcc::default()),
            Transport::AnthropicMessages => Assembler::Anthropic(AnthropicAcc::default()),
            Transport::Responses => Assembler::Responses(Box::new(
                responses
                    .unwrap_or_else(|| ResponsesAcc::new(String::new(), String::new(), vec![])),
            )),
        }
    }

    /// Consume one SSE event.
    pub fn on_sse(&mut self, ev: &SseEvent, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let data = ev.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let v: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(e) => {
                return Err(LlmError::ProviderStream {
                    status: None,
                    body: format!("malformed stream frame ({e}): {data}"),
                });
            }
        };
        if !v.is_object() {
            return Err(LlmError::ProviderStream {
                status: None,
                body: format!("malformed stream frame (not a JSON object): {data}"),
            });
        }
        match self {
            Assembler::Chat(a) => a.chunk(&v, out),
            Assembler::Anthropic(a) => {
                if ev.event == "error" && v.get("type").is_none() {
                    return Err(stream_error(&v));
                }
                a.event(&v, out)
            }
            Assembler::Responses(a) => {
                let mut v = v;
                if v.get("type").is_none() && !ev.event.is_empty() {
                    v["type"] = ev.event.clone().into();
                }
                a.event(&v, out)
            }
        }
    }

    /// Consume a complete non-streamed JSON response body (route ignored `stream: true`).
    pub fn on_final_json(&mut self, v: &Value, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        if v.get("error").is_some_and(|e| !e.is_null())
            && v.get("choices").is_none()
            && v.get("output").is_none()
        {
            return Err(stream_error(v));
        }
        match self {
            Assembler::Chat(a) => a.chunk(v, out),
            Assembler::Anthropic(a) => {
                *a = AnthropicAcc::from_message(v);
                for b in &a.blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => out.push(StreamEvent::TextDelta(
                            b["text"].as_str().unwrap_or("").into(),
                        )),
                        Some("thinking") => out.push(StreamEvent::ReasoningDelta(
                            b["thinking"].as_str().unwrap_or("").into(),
                        )),
                        _ => {}
                    }
                }
                Ok(())
            }
            Assembler::Responses(a) => {
                a.final_response = v.is_object().then(|| v.clone());
                Ok(())
            }
        }
    }

    /// End of stream: usage (if any) then `Done`.
    pub fn finish(self, out: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let (msg, finish, usage) = match self {
            Assembler::Chat(a) => {
                let u = a.usage.clone();
                let (m, f) = a.finish()?;
                (m, f, u)
            }
            Assembler::Anthropic(a) => {
                let u = (!a.usage.is_empty()).then(|| Value::Object(a.usage.clone()));
                let (m, f) = a.finish()?;
                (m, f, u)
            }
            Assembler::Responses(a) => {
                let mut u = None;
                let (m, f) = a.finish(&mut u)?;
                (m, f, u)
            }
        };
        if let Some(u) = usage {
            out.push(StreamEvent::Usage(u));
        }
        out.push(StreamEvent::Done {
            message: Box::new(msg),
            finish_reason: finish,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(t: Transport, raw: &str) -> Result<Vec<StreamEvent>, LlmError> {
        let mut p = SseParser::default();
        let mut evs = Vec::new();
        p.feed(raw.as_bytes(), &mut evs);
        p.finish(&mut evs);
        let mut a = Assembler::new(t, None);
        let mut out = Vec::new();
        for e in &evs {
            a.on_sse(e, &mut out)?;
        }
        a.finish(&mut out)?;
        Ok(out)
    }

    fn done(ev: &[StreamEvent]) -> (&Message, Option<&str>) {
        match ev.last() {
            Some(StreamEvent::Done {
                message,
                finish_reason,
            }) => (message, finish_reason.as_deref()),
            other => panic!("no Done: {other:?}"),
        }
    }

    #[test]
    fn non_object_frames_are_stream_errors_not_panics() {
        assert!(matches!(
            run(
                Transport::Responses,
                "event: response.created\ndata: \"x\"\n\n"
            ),
            Err(LlmError::ProviderStream { .. })
        ));
        // Non-object content_block, then a delta for it.
        let raw = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":5}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"b\"}}\n\n",
        );
        let _ = run(Transport::AnthropicMessages, raw);
        // Non-object `response` with streamed items.
        let raw = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":[1]}\n\n",
        );
        let _ = run(Transport::Responses, raw);
    }

    #[test]
    fn sse_framing_crlf_multiline_and_comments() {
        let mut p = SseParser::default();
        let mut out = Vec::new();
        p.feed(
            b": ping\r\nevent: a\r\ndata: x\r\ndata: y\r\n\r\ndata:z",
            &mut out,
        );
        assert_eq!(
            out,
            vec![SseEvent {
                event: "a".into(),
                data: "x\ny".into()
            }]
        );
        p.finish(&mut out);
        assert_eq!(out[1].data, "z");
    }

    #[test]
    fn chat_stream_assembles_text_reasoning_tools_usage() {
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let ev = run(Transport::ChatCompletions, raw).unwrap();
        let (m, f) = done(&ev);
        assert_eq!(f, Some("tool_calls"));
        assert_eq!(m.content, Some(json!("Hi")));
        assert_eq!(m.reasoning_content.as_deref(), Some("hm"));
        assert_eq!(
            m.tool_calls.as_ref().unwrap()[0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert!(ev.iter().any(|e| matches!(e, StreamEvent::Usage(_))));
    }

    #[test]
    fn ollama_parallel_calls_reusing_index_zero_split() {
        let raw = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        let ev = run(Transport::ChatCompletions, raw).unwrap();
        assert_eq!(done(&ev).0.tool_calls.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn empty_and_dropped_streams() {
        assert!(matches!(
            run(Transport::ChatCompletions, "data: [DONE]\n\n"),
            Err(LlmError::EmptyStream(_))
        ));
        let ev = run(
            Transport::ChatCompletions,
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
        )
        .unwrap();
        assert_eq!(
            done(&ev).1,
            None,
            "text without finish_reason or usage is a drop"
        );
        let err = run(
            Transport::ChatCompletions,
            "data: {\"error\":{\"code\":429,\"message\":\"slow\"}}\n\n",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            LlmError::ProviderStream {
                status: Some(429),
                ..
            }
        ));
    }

    #[test]
    fn refusal_only_becomes_content_filter() {
        let raw =
            "data: {\"choices\":[{\"delta\":{\"refusal\":\"no\"},\"finish_reason\":\"stop\"}]}\n\n";
        let ev = run(Transport::ChatCompletions, raw).unwrap();
        let (m, f) = done(&ev);
        assert_eq!(
            (m.content.clone(), f),
            (Some(json!("no")), Some("content_filter"))
        );
    }

    #[test]
    fn anthropic_stream_maps_blocks_and_stop_reason() {
        let raw = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"t\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu\",\"name\":\"f\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"x\\\":1}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
        );
        let ev = run(Transport::AnthropicMessages, raw).unwrap();
        let (m, f) = done(&ev);
        assert_eq!(f, Some("tool_calls"));
        assert_eq!(
            m.tool_calls.as_ref().unwrap()[0]["function"]["arguments"],
            "{\"x\": 1}"
        );
        assert_eq!(m.reasoning.as_deref(), Some("t"));
        assert!(
            m.extra.contains_key("anthropic_content_blocks"),
            "signed thinking + tool_use keeps block order"
        );
        assert_eq!(anthropic_finish_reason(Some("refusal")), "content_filter");
        assert_eq!(
            anthropic_finish_reason(Some("model_context_window_exceeded")),
            "length"
        );
    }

    #[test]
    fn anthropic_drop_mid_tool_use_is_empty_stream() {
        let raw = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"f\",\"input\":{}}}\n\n";
        assert!(matches!(
            run(Transport::AnthropicMessages, raw),
            Err(LlmError::EmptyStream(_))
        ));
    }

    #[test]
    fn responses_stream_completes_with_items() {
        let raw = concat!(
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[",
            "{\"type\":\"message\",\"id\":\"msg_1\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],",
            "\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        );
        let ev = run(Transport::Responses, raw).unwrap();
        let (m, f) = done(&ev);
        assert_eq!((m.content.clone(), f), (Some(json!("ok")), Some("stop")));
        assert_eq!(m.extra["codex_message_items"][0]["id"], "msg_1");
    }

    #[test]
    fn responses_reasoning_only_untrusted_is_incomplete() {
        let resp = json!({"status": "completed", "output": [{"type": "reasoning", "id": "rs_1", "encrypted_content": "e", "summary": [{"text": "s"}]}]});
        let (_, f) = normalize_responses(&resp, "xai_responses", "grok-4", true).unwrap();
        assert_eq!(f, "incomplete");
        let (_, f) =
            normalize_responses(&resp, "other:https://api.openai.com/v1", "gpt-5.5", true).unwrap();
        assert_eq!(f, "stop");
    }

    #[test]
    fn leaked_harmony_tool_call_text_detected() {
        assert!(leaked_tool_call_text(
            "to=functions.terminal {\"command\":\"ls\"}"
        ));
        assert!(leaked_tool_call_text(
            "Creating the script now.\n{\"cmd\": \"ls -la\"}"
        ));
        assert!(!leaked_tool_call_text("{\"cmd\": \"ls -la\"}"));
    }
}
