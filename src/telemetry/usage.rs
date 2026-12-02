use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
}
impl Usage {
    pub fn from_json(v: &Value, native: bool) -> Self {
        let number = |names: &[&str]| {
            names
                .iter()
                .find_map(|p| v.pointer(p).and_then(Value::as_u64))
        };
        let read = number(&[
            "/cache_read_input_tokens",
            "/prompt_cache_hit_tokens",
            "/prompt_tokens_details/cached_tokens",
            "/input_tokens_details/cached_tokens",
        ]);
        let write = number(&[
            "/cache_creation_input_tokens",
            "/prompt_tokens_details/cache_write_tokens",
        ])
        .or_else(|| {
            let a = number(&["/prompt_tokens_details/ephemeral_5m_input_tokens"]);
            let b = number(&["/prompt_tokens_details/ephemeral_1h_input_tokens"]);
            (a.is_some() || b.is_some()).then(|| a.unwrap_or(0) + b.unwrap_or(0))
        });
        let input = if native {
            number(&["/input_tokens"]).map(|n| n + read.unwrap_or(0) + write.unwrap_or(0))
        } else {
            number(&["/prompt_tokens", "/input_tokens"])
        };
        Self {
            input,
            output: number(&["/completion_tokens", "/output_tokens"]),
            cache_read: read,
            cache_write: write,
            reasoning: number(&[
                "/completion_tokens_details/reasoning_tokens",
                "/output_tokens_details/reasoning_tokens",
            ]),
        }
    }
}

/// Streaming parser never controls or buffers the inference response path.
#[derive(Default)]
pub struct Collector {
    pending: Vec<u8>,
    lines: Vec<String>,
    pub events: Vec<Value>,
    pub usage_json: Value,
    pub usage: Usage,
    pub response_id: Option<String>,
    pub finish_reason: Option<String>,
    pub first_token: bool,
    pub ended: bool,
    pub failed: bool,
    pub parse_errors: usize,
    pub bytes: usize,
    pub truncated: bool,
    pub raw_content_type: Option<String>,
    native: bool,
    streaming: bool,
}
const CAP: usize = 16 * 1024 * 1024;
impl Collector {
    pub fn new(native: bool, streaming: bool) -> Self {
        Self {
            native,
            streaming,
            ..Self::default()
        }
    }
    pub fn raw(content_type: String) -> Self {
        Self {
            raw_content_type: Some(content_type),
            ..Self::default()
        }
    }
    pub fn feed(&mut self, b: &[u8]) {
        self.bytes += b.len();
        if self.raw_content_type.is_some() {
            if !b.is_empty() {
                self.first_token = true;
            }
            return;
        }
        if self.bytes > CAP {
            self.truncated = true;
            return;
        }
        self.pending.extend_from_slice(b);
        if !self.streaming {
            return;
        }
        while let Some(i) = self.pending.iter().position(|b| *b == b'\n') {
            let bytes: Vec<_> = self.pending.drain(..=i).collect();
            let line = String::from_utf8_lossy(&bytes)
                .trim_end_matches(['\n', '\r'])
                .to_owned();
            if line.is_empty() {
                self.dispatch();
            } else if let Some(data) = line.strip_prefix("data:") {
                self.lines
                    .push(data.strip_prefix(' ').unwrap_or(data).into());
            }
        }
    }
    fn dispatch(&mut self) {
        if self.lines.is_empty() {
            return;
        }
        let data = self.lines.join("\n");
        self.lines.clear();
        if data.trim() == "[DONE]" {
            self.ended = true;
            return;
        }
        match serde_json::from_str::<Value>(&data) {
            Ok(v) => self.event(v),
            Err(_) => self.parse_errors += 1,
        }
    }
    fn event(&mut self, v: Value) {
        if v["type"] == "error"
            || v["type"] == "response.failed"
            || v["error"].is_object()
            || v.pointer("/base_resp/status_code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
        {
            self.failed = true;
        }
        if let Some(id) = v
            .get("id")
            .or_else(|| v.pointer("/message/id"))
            .or_else(|| v.pointer("/response/id"))
            .and_then(Value::as_str)
        {
            self.response_id = Some(id.into());
        }
        let usage = v
            .get("usage")
            .or_else(|| v.pointer("/message/usage"))
            .or_else(|| v.pointer("/response/usage"));
        if let Some(fields) = usage.and_then(Value::as_object) {
            if !self.usage_json.is_object() {
                self.usage_json = serde_json::json!({});
            }
            self.usage_json
                .as_object_mut()
                .unwrap()
                .extend(fields.clone());
            self.usage = Usage::from_json(&self.usage_json, self.native);
        }
        if let Some(chars) = v
            .pointer("/extra_info/usage_characters")
            .and_then(Value::as_u64)
        {
            if !self.usage_json.is_object() {
                self.usage_json = serde_json::json!({});
            }
            self.usage_json
                .as_object_mut()
                .unwrap()
                .insert("usage_characters".into(), serde_json::json!(chars));
        }
        if let Some(reason) = v
            .pointer("/choices/0/finish_reason")
            .or_else(|| v.pointer("/delta/stop_reason"))
            .or_else(|| v.get("stop_reason"))
            .or_else(|| v.pointer("/response/incomplete_details/reason"))
            .or_else(|| {
                (v["type"] == "response.completed" || v["type"] == "response.incomplete")
                    .then(|| v.pointer("/response/status"))
                    .flatten()
            })
            .or_else(|| {
                (v["object"] == "response")
                    .then(|| v.get("status"))
                    .flatten()
            })
            .and_then(Value::as_str)
        {
            self.finish_reason = Some(reason.into());
        }
        let minimax_sse_done = v.pointer("/data/status").and_then(Value::as_u64) == Some(2)
            && v.get("base_resp").is_some_and(Value::is_object);
        if v["type"] == "message_stop"
            || v["type"] == "response.completed"
            || v["type"] == "response.incomplete"
            || minimax_sse_done
            || matches!(
                v["type"].as_str(),
                Some(
                    "transcript.text.done"
                        | "image_generation.completed"
                        | "image_edit.completed"
                        | "speech.audio.done"
                )
            )
        {
            self.ended = true;
        }
        let delta = v.pointer("/choices/0/delta").or_else(|| v.get("delta"));
        let responses_delta = v["type"].as_str().is_some_and(|t| {
            [
                "response.output_text.delta",
                "response.reasoning_summary_text.delta",
                "response.reasoning_text.delta",
                "response.function_call_arguments.delta",
                "response.refusal.delta",
                "transcript.text.delta",
                "image_generation.partial_image",
                "image_edit.partial_image",
                "speech.audio.delta",
            ]
            .contains(&t)
        });
        let minimax_audio = v
            .pointer("/data/audio")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let glm_tts_audio = delta.is_some_and(|d| {
            d.get("return_sample_rate").is_some()
                && d["content"].as_str().is_some_and(|s| !s.is_empty())
        }) || (v.get("return_sample_rate").is_some()
            && v["content"].as_str().is_some_and(|s| !s.is_empty()));
        if delta.is_some_and(|d| {
            [
                "content",
                "reasoning_content",
                "text",
                "thinking",
                "partial_json",
            ]
            .iter()
            .any(|k| d[*k].as_str().is_some_and(|s| !s.is_empty()))
                || d["tool_calls"].is_array()
        }) || v.pointer("/content_block/type") == Some(&Value::String("tool_use".into()))
            || responses_delta
            || minimax_audio
            || glm_tts_audio
        {
            self.first_token = true;
        }
        self.events.push(v);
    }
    pub fn finish(&mut self) {
        if self.raw_content_type.is_some() {
            self.ended = true;
            return;
        }
        if !self.streaming {
            match serde_json::from_slice::<Value>(&self.pending) {
                Ok(v) => {
                    self.event(v);
                    self.ended = true;
                }
                Err(_) => self.parse_errors += 1,
            }
            self.pending.clear();
        } else if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&self.pending).to_string();
            self.pending.clear();
            if let Some(v) = line.strip_prefix("data:") {
                self.lines.push(v.trim().into());
            }
            self.dispatch();
        } else {
            self.dispatch();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn cache_is_counted_once_and_unknown_is_not_zero() {
        let d = Usage::from_json(
            &json!({"prompt_tokens":100,"completion_tokens":20,"prompt_cache_hit_tokens":80,"completion_tokens_details":{"reasoning_tokens":10}}),
            false,
        );
        assert_eq!(d.input, Some(100));
        assert_eq!(d.cache_read, Some(80));
        assert_eq!(d.output, Some(20));
        let a = Usage::from_json(
            &json!({"input_tokens":10,"cache_read_input_tokens":80,"cache_creation_input_tokens":10,"output_tokens":20}),
            true,
        );
        assert_eq!(a.input, Some(100));
        assert!(Usage::default().cache_read.is_none());
    }
    #[test]
    fn fragmented_utf8_crlf_and_cumulative_native_usage() {
        let mut c = Collector::new(true, true);
        let s = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_fixture\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":30,\"output_tokens\":1}}}\r\n\r\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"你好\"}}\n\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9},\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        for b in s.as_bytes().chunks(1) {
            c.feed(b);
        }
        c.finish();
        assert_eq!(c.parse_errors, 0);
        assert_eq!(c.usage.input, Some(40));
        assert_eq!(c.usage.output, Some(9));
        assert!(c.first_token && c.ended);
    }
    #[test]
    fn trailing_usage_survives_done_marker() {
        let mut c = Collector::new(false, true);
        c.feed(
            b"data: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n",
        );
        c.finish();
        assert_eq!(c.usage.input, Some(12));
        assert!(c.ended);
    }
    #[test]
    fn error_events_are_not_counted_as_success_even_with_done_marker() {
        let mut c = Collector::new(false, true);
        c.feed(b"data: {\"error\":{\"message\":\"fixture error\"}}\n\ndata: [DONE]\n\n");
        c.finish();
        assert!(c.failed && c.ended);
        assert!(c.usage.input.is_none());
    }
    #[test]
    fn responses_api_stream_non_stream_and_failed_events() {
        let mut stream = Collector::new(false, true);
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_stream_1\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_stream_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":40,\"input_tokens_details\":{\"cached_tokens\":16},\"output_tokens\":8,\"output_tokens_details\":{\"reasoning_tokens\":2}}}}\n\n"
        );
        stream.feed(sse.as_bytes());
        stream.finish();
        assert_eq!(stream.parse_errors, 0);
        assert!(stream.first_token && stream.ended && !stream.failed);
        assert_eq!(stream.response_id.as_deref(), Some("resp_stream_1"));
        assert_eq!(stream.finish_reason.as_deref(), Some("completed"));
        assert_eq!(stream.usage.input, Some(40));
        assert_eq!(stream.usage.cache_read, Some(16));
        assert_eq!(stream.usage.output, Some(8));
        assert_eq!(stream.usage.reasoning, Some(2));

        let mut non_stream = Collector::new(false, false);
        let json_body = serde_json::json!({
            "id": "resp_sync_1",
            "object": "response",
            "status": "completed",
            "usage": {
                "input_tokens": 25,
                "output_tokens": 5,
                "input_tokens_details": {"cached_tokens": 10},
                "output_tokens_details": {"reasoning_tokens": 1}
            }
        });
        non_stream.feed(json_body.to_string().as_bytes());
        non_stream.finish();
        assert!(non_stream.ended && !non_stream.failed);
        assert_eq!(non_stream.response_id.as_deref(), Some("resp_sync_1"));
        assert_eq!(non_stream.finish_reason.as_deref(), Some("completed"));
        assert_eq!(non_stream.usage.input, Some(25));
        assert_eq!(non_stream.usage.output, Some(5));
        assert_eq!(non_stream.usage.cache_read, Some(10));
        assert_eq!(non_stream.usage.reasoning, Some(1));

        let mut failed = Collector::new(false, true);
        failed.feed(b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_fail_1\",\"status\":\"failed\"}}\n\n");
        failed.finish();
        assert!(failed.failed);
        assert_eq!(failed.response_id.as_deref(), Some("resp_fail_1"));
    }
    #[test]
    fn raw_binary_collector_and_media_sse_events() {
        let mut raw = Collector::raw("audio/mpeg".into());
        let payload = b"\x00\xff\xfeRIFFbinary";
        raw.feed(payload);
        raw.finish();
        assert_eq!(raw.parse_errors, 0);
        assert!(raw.ended && raw.first_token && !raw.failed);
        assert_eq!(raw.bytes, payload.len());
        assert!(!raw.truncated);

        let mut sse = Collector::new(false, true);
        sse.feed(
            b"data: {\"type\":\"transcript.text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"transcript.text.done\",\"text\":\"hi\",\"usage\":{\"type\":\"tokens\",\"input_tokens\":10,\"output_tokens\":2}}\n\n",
        );
        sse.finish();
        assert_eq!(sse.parse_errors, 0);
        assert!(sse.first_token && sse.ended && !sse.failed);
        assert_eq!(sse.usage.input, Some(10));
        assert_eq!(sse.usage.output, Some(2));
    }
    #[test]
    fn minimax_and_glm_tts_streams_and_tokenizer_estimates() {
        // MiniMax SSE TTS: data.audio -> first_token, data.status == 2 + base_resp -> ended, usage_characters preserved without token mapping
        let mut mm = Collector::new(false, true);
        mm.feed(
            b"data: {\"data\":{\"audio\":\"494433\",\"status\":1},\"trace_id\":\"t1\"}\n\ndata: {\"data\":{\"audio\":\"\",\"status\":2},\"extra_info\":{\"usage_characters\":55},\"base_resp\":{\"status_code\":0,\"status_msg\":\"success\"}}\n\n",
        );
        mm.finish();
        assert_eq!(mm.parse_errors, 0);
        assert!(mm.first_token && mm.ended && !mm.failed);
        assert_eq!(mm.usage_json["usage_characters"], 55);
        assert!(mm.usage.input.is_none());
        assert!(mm.usage.output.is_none());

        // MiniMax non-zero base_resp.status_code -> failed
        let mut mm_err = Collector::new(false, false);
        mm_err.feed(
            b"{\"base_resp\":{\"status_code\":2061,\"status_msg\":\"token plan not support model\"}}",
        );
        mm_err.finish();
        assert!(mm_err.failed);

        // GLM TTS SSE: choices[0].delta with return_sample_rate + content -> first_token
        let mut glm_tts = Collector::new(false, true);
        glm_tts.feed(
            b"data: {\"choices\":[{\"delta\":{\"return_sample_rate\":24000,\"content\":\"AAAA\"}}]}\n\ndata: [DONE]\n\n",
        );
        glm_tts.finish();
        assert!(glm_tts.first_token && glm_tts.ended && !glm_tts.failed);

        // Kimi tokenizer estimate & Anthropic count_tokens do not populate billed token columns
        let mut kimi_tok = Collector::new(false, false);
        kimi_tok.feed(b"{\"data\":{\"total_tokens\":42}}");
        kimi_tok.finish();
        assert!(kimi_tok.ended && !kimi_tok.failed);
        assert!(kimi_tok.usage.input.is_none());
        assert!(kimi_tok.usage.output.is_none());

        let mut ant_tok = Collector::new(true, false);
        ant_tok.feed(b"{\"input_tokens\":42}");
        ant_tok.finish();
        assert!(ant_tok.ended && !ant_tok.failed);
        assert!(ant_tok.usage.input.is_none());
        assert!(ant_tok.usage.output.is_none());
    }
}
