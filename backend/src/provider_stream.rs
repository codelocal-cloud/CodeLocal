//! Bounded, incremental upstream SSE parser for the three BYOK text protocols.
//! No tool execution, reasoning disclosure, raw upstream errors or synthesized deltas.
use crate::provider_transport::ProbeError;
use serde_json::Value;

const MAX_WIRE: usize = 2 * 1024 * 1024;
const MAX_FRAME: usize = 64 * 1024;
const MAX_TEXT: usize = 128 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Item {
    Delta(String),
    Done,
}
#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) struct Usage {
    pub input: i64,
    pub output: i64,
    pub total: i64,
}
fn counts(v: &Value, input: &str, output: &str, total: &str) -> Option<Usage> {
    let i = v[input].as_i64()?;
    let o = v[output].as_i64()?;
    let t = v[total].as_i64()?;
    if !(0..=10_000_000).contains(&i)
        || !(0..=10_000_000).contains(&o)
        || i.checked_add(o) != Some(t)
        || t == 0
    {
        return None;
    }
    Some(Usage {
        input: i,
        output: o,
        total: t,
    })
}

pub(crate) struct Decoder {
    protocol: String,
    wire: usize,
    text: usize,
    buf: Vec<u8>,
    cursor: usize,
    data: String,
    event: String,
    finish: bool,
    truncated: bool,
    anthropic_input: Option<i64>,
    done: bool,
    usage: Option<Usage>,
    tools_enabled: bool,
    native_unsupported: bool,
    tools: crate::chat_tools::Collector,
}
impl Decoder {
    pub fn new(protocol: &str) -> Self {
        Self {
            protocol: protocol.into(),
            wire: 0,
            text: 0,
            buf: vec![],
            cursor: 0,
            data: String::new(),
            event: String::new(),
            finish: false,
            truncated: false,
            anthropic_input: None,
            done: false,
            usage: None,
            tools_enabled: false,
            native_unsupported: false,
            tools: Default::default(),
        }
    }
    pub fn with_tools(protocol: &str) -> Self {
        let mut d = Self::new(protocol);
        d.tools_enabled = true;
        d
    }
    pub(crate) fn native_context(&self, prompt: &str) -> Option<String> {
        if !self.done || self.native_unsupported || self.text != 0 {
            return None;
        }
        crate::chat_native::Context::capture(&self.protocol, prompt, self.tools.native_call()?)
    }
    pub fn proposal(&self) -> Result<Option<crate::chat_tools::Proposal>, ProbeError> {
        if !self.done {
            return Err(ProbeError::Response);
        }
        self.tools.proposal()
    }
    pub fn truncated(&self) -> bool {
        self.truncated
    }
    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), ProbeError> {
        self.wire = self
            .wire
            .checked_add(chunk.len())
            .ok_or(ProbeError::Response)?;
        if self.wire > MAX_WIRE {
            return Err(ProbeError::Response);
        }
        if self.cursor > 0 {
            self.buf.drain(..self.cursor);
            self.cursor = 0;
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }
    pub fn next(&mut self) -> Result<Option<Item>, ProbeError> {
        if self.done {
            return Ok(None);
        }
        while let Some(n) = self.buf[self.cursor..].iter().position(|b| *b == b'\n') {
            if n > MAX_FRAME {
                return Err(ProbeError::Response);
            }
            let end = self.cursor + n;
            let line = std::str::from_utf8(&self.buf[self.cursor..end])
                .map_err(|_| ProbeError::Response)?
                .trim_end_matches('\r');
            self.cursor = end + 1;
            if line.is_empty() {
                if self.data.is_empty() {
                    self.event.clear();
                    continue;
                }
                let data = std::mem::take(&mut self.data);
                let event = std::mem::take(&mut self.event);
                if let Some(item) = self.frame(&event, &data)? {
                    return Ok(Some(item));
                }
            } else if let Some(s) = line.strip_prefix("data:") {
                let s = s.strip_prefix(' ').unwrap_or(s);
                if self.data.len() + s.len() + 1 > MAX_FRAME {
                    return Err(ProbeError::Response);
                }
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(s);
            } else if let Some(s) = line.strip_prefix("event:") {
                self.event = s.trim().to_owned();
            }
        }
        if self.buf.len() - self.cursor > MAX_FRAME {
            return Err(ProbeError::Response);
        }
        Ok(None)
    }
    fn delta(&mut self, text: &str) -> Result<Option<Item>, ProbeError> {
        if self.finish {
            return Err(ProbeError::Response);
        }
        self.text = self
            .text
            .checked_add(text.len())
            .ok_or(ProbeError::Response)?;
        if self.text > MAX_TEXT {
            return Err(ProbeError::Response);
        }
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(Item::Delta(text.into())))
    }
    fn complete(&mut self) -> Result<Option<Item>, ProbeError> {
        if !self.finish
            || (self.text == 0 && !self.tools.has_call())
            || self.tools.proposal().is_err()
        {
            return Err(ProbeError::Response);
        }
        self.done = true;
        Ok(Some(Item::Done))
    }
    fn frame(&mut self, event: &str, data: &str) -> Result<Option<Item>, ProbeError> {
        if data == "[DONE]" {
            return if self.protocol == "chat_completions" {
                self.complete()
            } else {
                Err(ProbeError::Response)
            };
        }
        let v: Value = serde_json::from_str(data).map_err(|_| ProbeError::Response)?;
        if event == "error" || v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(ProbeError::Upstream);
        }
        match self.protocol.as_str() {
            "chat_completions" => {
                let choices = v["choices"].as_array().ok_or(ProbeError::Response)?;
                if let Some(usage) = counts(
                    &v["usage"],
                    "prompt_tokens",
                    "completion_tokens",
                    "total_tokens",
                ) {
                    self.usage = Some(usage);
                }
                if choices.is_empty() {
                    return Ok(None);
                }
                if choices.len() != 1 || choices[0]["index"] != 0 {
                    return Err(ProbeError::Response);
                }
                let c = &choices[0];
                let d = &c["delta"];
                if d.as_object().is_none_or(|o| {
                    o.iter().any(|(k, v)| {
                        !matches!(k.as_str(), "role" | "content" | "tool_calls") && !v.is_null()
                    })
                }) {
                    self.native_unsupported = true;
                }
                if d.get("function_call").is_some_and(|x| !x.is_null()) {
                    return Err(ProbeError::Response);
                }
                if let Some(calls) = d.get("tool_calls").filter(|x| !x.is_null()) {
                    if !self.tools_enabled || self.finish {
                        return Err(ProbeError::Response);
                    }
                    self.tools.chat_chunk(calls)?;
                }
                let item = if let Some(text) = d["content"].as_str() {
                    self.delta(text)?
                } else {
                    None
                };
                if let Some(reason) = c["finish_reason"].as_str() {
                    if self.finish {
                        return Err(ProbeError::Response);
                    }
                    if self.tools.has_call() {
                        if reason != "tool_calls" {
                            return Err(ProbeError::Response);
                        }
                        self.tools.chat_finish()?;
                    } else if !matches!(reason, "stop" | "length") {
                        return Err(ProbeError::Response);
                    }
                    self.truncated = reason == "length";
                    self.finish = true;
                }
                Ok(item)
            }
            "responses" => {
                let kind = v["type"].as_str().ok_or(ProbeError::Response)?;
                if !event.is_empty() && event != kind {
                    return Err(ProbeError::Response);
                }
                if kind.starts_with("response.reasoning")
                    || (matches!(
                        kind,
                        "response.output_item.added" | "response.output_item.done"
                    ) && v["item"]["type"] != "function_call")
                    || matches!(
                        kind,
                        "response.content_part.added"
                            | "response.content_part.done"
                            | "response.output_text.done"
                    )
                {
                    self.native_unsupported = true;
                }
                if kind == "response.completed"
                    && v["response"]["output"]
                        .as_array()
                        .is_none_or(|a| a.len() != 1 || a[0]["type"] != "function_call")
                {
                    self.native_unsupported = true;
                }
                if self.tools_enabled && self.tools.responses(kind, &v)? {
                    return Ok(None);
                }
                match kind {
                    "response.output_text.delta" => {
                        self.delta(v["delta"].as_str().ok_or(ProbeError::Response)?)
                    }
                    "response.completed" => {
                        if v["response"]["status"] != "completed" {
                            return Err(ProbeError::Response);
                        }
                        self.tools.responses_finish(&v["response"]["output"])?;
                        self.usage = counts(
                            &v["response"]["usage"],
                            "input_tokens",
                            "output_tokens",
                            "total_tokens",
                        );
                        self.finish = true;
                        self.complete()
                    }
                    "response.failed" | "response.incomplete" | "error" => {
                        Err(ProbeError::Upstream)
                    }
                    "response.output_item.added" | "response.output_item.done" => {
                        if !matches!(v["item"]["type"].as_str(), Some("message" | "reasoning")) {
                            return Err(ProbeError::Response);
                        }
                        Ok(None)
                    }
                    "response.created"
                    | "response.in_progress"
                    | "response.content_part.added"
                    | "response.content_part.done"
                    | "response.output_text.done"
                    | "response.reasoning_summary_part.added"
                    | "response.reasoning_summary_part.done"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_summary_text.done" => Ok(None),
                    _ => Err(ProbeError::Response),
                }
            }
            "anthropic_messages" => {
                let kind = v["type"].as_str().ok_or(ProbeError::Response)?;
                if !event.is_empty() && event != kind {
                    return Err(ProbeError::Response);
                }
                if (kind == "content_block_start" && v["content_block"]["type"] != "tool_use")
                    || (kind == "content_block_delta" && v["delta"]["type"] != "input_json_delta")
                    || (kind == "content_block_stop" && v["index"] != 0)
                {
                    self.native_unsupported = true;
                }
                if self.tools_enabled && self.tools.anthropic(kind, &v)? {
                    if self.finish {
                        return Err(ProbeError::Response);
                    }
                    return Ok(None);
                }
                match kind {
                    "content_block_start" => match v["content_block"]["type"].as_str() {
                        Some("text") => self.delta(
                            v["content_block"]["text"]
                                .as_str()
                                .ok_or(ProbeError::Response)?,
                        ),
                        Some("thinking" | "redacted_thinking") => Ok(None),
                        _ => Err(ProbeError::Response),
                    },
                    "content_block_delta" => match v["delta"]["type"].as_str() {
                        Some("text_delta") => {
                            self.delta(v["delta"]["text"].as_str().ok_or(ProbeError::Response)?)
                        }
                        Some("thinking_delta" | "signature_delta") => Ok(None),
                        _ => Err(ProbeError::Response),
                    },
                    "message_delta" => {
                        let reason = v["delta"]["stop_reason"].as_str();
                        if self.finish
                            || if self.tools.has_call() {
                                reason != Some("tool_use") || self.tools.proposal().is_err()
                            } else {
                                !matches!(reason, Some("end_turn" | "max_tokens" | "stop_sequence"))
                            }
                        {
                            return Err(ProbeError::Response);
                        }
                        self.truncated = v["delta"]["stop_reason"] == "max_tokens";
                        self.finish = true;
                        self.usage = self.anthropic_input.and_then(|i| {
                            let o = v["usage"]["output_tokens"].as_i64()?;
                            let total = i.checked_add(o)?;
                            if !(0..=10_000_000).contains(&o) || total == 0 {
                                return None;
                            }
                            Some(Usage {
                                input: i,
                                output: o,
                                total,
                            })
                        });
                        Ok(None)
                    }
                    "message_stop" => self.complete(),
                    "message_start" => {
                        let u = &v["message"]["usage"];
                        self.anthropic_input = (|| {
                            let base = u["input_tokens"].as_i64()?;
                            let mut sum = base;
                            if !(0..=10_000_000).contains(&base) {
                                return None;
                            }
                            for field in ["cache_creation_input_tokens", "cache_read_input_tokens"]
                            {
                                if let Some(n) = u.get(field) {
                                    let n = n.as_i64()?;
                                    if !(0..=10_000_000).contains(&n) {
                                        return None;
                                    }
                                    sum = sum.checked_add(n)?;
                                }
                            }
                            (sum <= 10_000_000).then_some(sum)
                        })();
                        Ok(None)
                    }
                    "content_block_stop" | "ping" => Ok(None),
                    "error" => Err(ProbeError::Upstream),
                    _ => Err(ProbeError::Response),
                }
            }
            _ => Err(ProbeError::Response),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_utf8_and_crlf_are_incremental() {
        let mut d = Decoder::new("chat_completions");
        let wire = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Xin chào\"},\"finish_reason\":null}]}\r\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let mut items = vec![];
        for byte in wire.as_bytes() {
            d.push(&[*byte]).unwrap();
            while let Some(i) = d.next().unwrap() {
                items.push(i);
            }
        }
        assert_eq!(items, vec![Item::Delta("Xin chào".into()), Item::Done]);
    }
    #[test]
    fn responses_and_anthropic_only_emit_text() {
        for (protocol, frames) in [
            (
                "responses",
                vec![
                    r#"{"type":"response.output_text.delta","delta":"OK"}"#,
                    r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}}"#,
                ],
            ),
            (
                "anthropic_messages",
                vec![
                    r#"{"type":"message_start","message":{"usage":{"input_tokens":1,"cache_read_input_tokens":1}}}"#,
                    r#"{"type":"content_block_start","content_block":{"type":"text","text":""}}"#,
                    r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hidden"}}"#,
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"OK"}}"#,
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                    r#"{"type":"message_stop"}"#,
                ],
            ),
        ] {
            let mut d = Decoder::new(protocol);
            let mut items = vec![];
            for frame in frames {
                d.push(format!("data: {frame}\n\n").as_bytes()).unwrap();
                while let Some(i) = d.next().unwrap() {
                    items.push(i);
                }
            }
            assert_eq!(items, vec![Item::Delta("OK".into()), Item::Done]);
            assert_eq!(
                d.usage(),
                Some(Usage {
                    input: 2,
                    output: 1,
                    total: 3
                })
            );
        }
    }
    fn frame(d: &mut Decoder, v: &Value) -> Result<Option<Item>, ProbeError> {
        d.push(format!("data: {v}\n\n").as_bytes())?;
        d.next()
    }
    #[test]
    fn chat_tool_proposal_is_not_available_until_done() {
        use serde_json::json;
        let mut d = Decoder::with_tools("chat_completions");
        let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","id":"call_1","function":{"name":"workspace_info","arguments":"{\"workspaceKey\":"}}]}}]});
        let second = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"dev::workspace\"}"}}]}}]});
        assert_eq!(frame(&mut d, &first), Ok(None));
        assert_eq!(frame(&mut d, &second), Ok(None));
        assert!(d.proposal().is_err());
        assert_eq!(
            frame(
                &mut d,
                &json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
            ),
            Ok(None)
        );
        assert!(d.proposal().is_err());
        d.push(b"data: [DONE]\n\n").unwrap();
        assert_eq!(d.next(), Ok(Some(Item::Done)));
        assert_eq!(
            serde_json::to_value(d.proposal().unwrap().unwrap()).unwrap(),
            json!({"callId":"call_1","name":"workspace_info","arguments":{"workspaceKey":"dev::workspace"}})
        );
        let raw = d.native_context("original prompt").unwrap();
        let context: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(context["prompt"], "original prompt");
        assert_eq!(
            context["call"]["arguments"],
            r#"{"workspaceKey":"dev::workspace"}"#
        );
        let mut normal = Decoder::new("chat_completions");
        assert_eq!(frame(&mut normal, &first), Err(ProbeError::Response));
    }
    #[test]
    fn responses_proposal_requires_matching_final_snapshot() {
        use serde_json::json;
        let start = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"workspace_list","arguments":""}});
        let fragment = json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{}"});
        let arguments = json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":"{}"});
        let item = json!({"type":"function_call","status":"completed","id":"fc_1","call_id":"call_1","name":"workspace_list","arguments":"{}"});
        let end = json!({"type":"response.output_item.done","output_index":0,"item":item});
        for corrupt in [false, true] {
            let mut d = Decoder::with_tools("responses");
            for v in [&start, &fragment, &arguments, &end] {
                assert_eq!(frame(&mut d, v), Ok(None));
            }
            assert!(d.proposal().is_err());
            let mut final_item = item.clone();
            if corrupt {
                final_item["name"] = json!("workspace_info");
            }
            let result = frame(
                &mut d,
                &json!({"type":"response.completed","response":{"status":"completed","output":[final_item]}}),
            );
            if corrupt {
                assert_eq!(result, Err(ProbeError::Response));
            } else {
                assert_eq!(result, Ok(Some(Item::Done)));
                assert_eq!(d.proposal().unwrap().unwrap().call_id, "call_1");
                let raw: Value =
                    serde_json::from_str(&d.native_context("question").unwrap()).unwrap();
                assert_eq!(raw["call"]["itemId"], "fc_1");
            }
        }
    }
    #[test]
    fn anthropic_proposal_requires_closed_block_and_tool_stop() {
        use serde_json::json;
        let start = json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"workspace_list","input":{}}});
        for valid in [true, false] {
            let mut d = Decoder::with_tools("anthropic_messages");
            assert_eq!(frame(&mut d, &start), Ok(None));
            if valid {
                assert_eq!(
                    frame(&mut d, &json!({"type":"content_block_stop","index":0})),
                    Ok(None)
                );
            }
            let stop = frame(
                &mut d,
                &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            );
            if valid {
                assert_eq!(stop, Ok(None));
                assert!(d.proposal().is_err());
                assert_eq!(
                    frame(&mut d, &json!({"type":"message_stop"})),
                    Ok(Some(Item::Done))
                );
                assert_eq!(d.proposal().unwrap().unwrap().call_id, "toolu_1");
                assert!(d.native_context("question").is_some());
            } else {
                assert_eq!(stop, Err(ProbeError::Response));
            }
        }
    }
    #[test]
    fn native_capture_rejects_mixed_or_reasoning_content() {
        use serde_json::json;
        for delta in [
            json!({"reasoning_content":"not retained"}),
            json!({"content":"mixed text"}),
        ] {
            let mut d = Decoder::with_tools("chat_completions");
            d.push(
                format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":delta}]})
                )
                .as_bytes(),
            )
            .unwrap();
            while d.next().unwrap().is_some() {}
            assert_eq!(
                frame(
                    &mut d,
                    &json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","id":"call_1","function":{"name":"workspace_list","arguments":"{}"}}]}}]})
                ),
                Ok(None)
            );
            assert_eq!(
                frame(
                    &mut d,
                    &json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
                ),
                Ok(None)
            );
            d.push(b"data: [DONE]\n\n").unwrap();
            assert_eq!(d.next(), Ok(Some(Item::Done)));
            assert!(d.proposal().unwrap().is_some());
            assert!(d.native_context("question").is_none());
        }
    }
    #[test]
    fn tool_fragments_reject_unknown_parallel_and_oversize() {
        use serde_json::json;
        let first = |name: &str, args: &str| json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","id":"call_1","function":{"name":name,"arguments":args}}]}}]});
        let mut d = Decoder::with_tools("chat_completions");
        assert_eq!(
            frame(&mut d, &first("terminal", "{}")),
            Err(ProbeError::Response)
        );
        let mut d = Decoder::with_tools("chat_completions");
        assert_eq!(
            frame(&mut d, &first("workspace_list", &"x".repeat(2049))),
            Err(ProbeError::Response)
        );
        let mut d = Decoder::with_tools("chat_completions");
        assert_eq!(frame(&mut d, &first("workspace_list", "{}")), Ok(None));
        assert_eq!(
            frame(
                &mut d,
                &json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"type":"function","id":"call_2","function":{"name":"workspace_list","arguments":"{}"}}]}}]})
            ),
            Err(ProbeError::Response)
        );
    }
    #[test]
    fn incomplete_tool_error_and_bounds_fail_closed() {
        let mut d = Decoder::new("chat_completions");
        d.push(b"data: [DONE]\n\n").unwrap();
        assert_eq!(d.next(), Err(ProbeError::Response));
        let mut d = Decoder::new("responses");
        d.push(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\"}}\n\n").unwrap();
        assert_eq!(d.next(), Err(ProbeError::Response));
        let mut d = Decoder::new("responses");
        d.push(b"event: error\ndata: {\"error\":\"private\"}\n\n")
            .unwrap();
        assert_eq!(d.next(), Err(ProbeError::Upstream));
        let mut d = Decoder::new("responses");
        d.push(&vec![b'x'; MAX_FRAME + 1]).unwrap();
        assert_eq!(d.next(), Err(ProbeError::Response));
        assert_eq!(d.push(&vec![0; MAX_WIRE]), Err(ProbeError::Response));
    }
}
