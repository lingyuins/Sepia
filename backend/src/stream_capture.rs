use crate::protocol::{ContentBlock, StreamEvent};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub(crate) const BODY_LIMIT: usize = 1024 * 1024;
pub(crate) const RESPONSE_LIMIT: usize = 16 * BODY_LIMIT;
pub(crate) const FRAME_ERROR: &str = "upstream stream frame exceeds 1 MiB limit";
pub(crate) const RETENTION_ERROR: &str = "response stream retention budget exceeded (16 MiB)";

/// One budget for Responses encoder state, reconstructed output and replay.
/// State charges reserve the bounded terminal prefix too; replay charges include
/// per-node overhead, so empty tools/events cannot bypass the bound. The final
/// reserve covers fixed error metadata even after content admission stops.
#[derive(Clone)]
pub(crate) struct ResponseBudget(Arc<AtomicUsize>);
impl ResponseBudget {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(RESPONSE_LIMIT - 64 * 1024)))
    }
    pub(crate) fn charge(&self, bytes: usize) -> bool {
        let mut left = self.0.load(Ordering::Relaxed);
        loop {
            let Some(next) = left.checked_sub(bytes) else {
                return false;
            };
            match self
                .0
                .compare_exchange_weak(left, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(current) => left = current,
            }
        }
    }
}

fn block_bytes(block: &ContentBlock) -> usize {
    let opt = |s: &Option<String>| s.as_ref().map_or(0, String::len);
    match block {
        ContentBlock::Text(s) | ContentBlock::OpenAIReasoning(s) => s.len(),
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => id.len() + name.len() + arguments.len(),
        ContentBlock::ToolResult {
            call_id,
            name,
            content,
            ..
        } => call_id.len() + opt(name) + content.len(),
        ContentBlock::Image {
            url,
            data,
            media_type,
            file_id,
        } => opt(url) + opt(data) + media_type.len() + opt(file_id),
        ContentBlock::Audio { data, media_type } => data.len() + media_type.len(),
        ContentBlock::File {
            url,
            data,
            media_type,
            filename,
            file_id,
        } => opt(url) + opt(data) + opt(media_type) + opt(filename) + opt(file_id),
        ContentBlock::AnthropicThinking(value) => value.to_string().len(),
    }
}
pub(crate) fn event_bytes(event: &StreamEvent) -> usize {
    256 + match event {
        StreamEvent::Delta(text) => text.len(),
        StreamEvent::Content(block) => block_bytes(block),
        StreamEvent::ToolCallStart { id, name, .. } => id.len() + name.len(),
        StreamEvent::ToolCallDelta { arguments, .. } => arguments.len(),
        _ => 0,
    }
}
/// Appending a delta grows strings, not the number of retained state nodes.
/// Reserve string capacity/serialized terminal copies without charging a new
/// node for every fragment of the same text or tool argument.
pub(crate) fn response_state_bytes(event: &StreamEvent) -> usize {
    let (payload, node) = match event {
        StreamEvent::Delta(text)
        | StreamEvent::ToolCallDelta {
            arguments: text, ..
        } => (text.len(), 0),
        StreamEvent::Content(ContentBlock::Text(text)) => (text.len(), 256),
        StreamEvent::Content(ContentBlock::OpenAIReasoning(text)) => (text.len(), 0),
        StreamEvent::ToolCallStart { id, name, .. } => (id.len() + name.len(), 256),
        StreamEvent::Content(block @ ContentBlock::ToolCall { .. }) => (block_bytes(block), 256),
        StreamEvent::Content(block @ ContentBlock::AnthropicThinking(_)) => {
            (block_bytes(block), 256)
        }
        _ => (0, 0),
    };
    payload.saturating_mul(3).saturating_add(node)
}
fn prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Disabled streams hold no content or call map. Body logging retains only a
/// bounded UTF-8 prefix; Responses owns its complete output in the encoder.
pub(crate) struct ContentCapture {
    content: Option<Vec<ContentBlock>>,
    calls: HashMap<usize, usize>,
    left: usize,
    total: usize,
    truncated: bool,
}
impl ContentCapture {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            content: enabled.then(Vec::new),
            calls: HashMap::new(),
            left: BODY_LIMIT,
            total: 0,
            truncated: false,
        }
    }
    pub(crate) fn record(&mut self, event: &StreamEvent) {
        if self.content.is_none() {
            return;
        }
        let cost = event_bytes(event);
        if !matches!(
            event,
            StreamEvent::Delta(_)
                | StreamEvent::Content(_)
                | StreamEvent::ToolCallStart { .. }
                | StreamEvent::ToolCallDelta { .. }
        ) {
            return;
        }
        self.total = self.total.saturating_add(cost);
        let content = self.content.as_mut().unwrap();
        if self.left == 0 {
            self.truncated = true;
            return;
        }
        match event {
            StreamEvent::Delta(text) | StreamEvent::Content(ContentBlock::Text(text)) => {
                let overhead = if matches!(content.last(), Some(ContentBlock::Text(_))) {
                    0
                } else {
                    256
                };
                let captured = prefix(text, self.left.saturating_sub(overhead));
                if !captured.is_empty() {
                    if let Some(ContentBlock::Text(existing)) = content.last_mut() {
                        existing.push_str(captured);
                    } else {
                        content.push(ContentBlock::Text(captured.to_owned()));
                        self.left -= overhead;
                    }
                    self.left -= captured.len();
                }
                if captured.len() != text.len() {
                    self.truncated = true;
                    self.left = 0;
                }
            }
            StreamEvent::ToolCallDelta { index, arguments } => {
                if let Some(ContentBlock::ToolCall {
                    arguments: existing,
                    ..
                }) = self
                    .calls
                    .get(index)
                    .and_then(|position| content.get_mut(*position))
                {
                    let captured = prefix(arguments, self.left);
                    existing.push_str(captured);
                    self.left -= captured.len();
                    if captured.len() != arguments.len() {
                        self.truncated = true;
                        self.left = 0;
                    }
                }
            }
            StreamEvent::ToolCallStart { index, id, name } if cost <= self.left => {
                self.calls.insert(*index, content.len());
                content.push(ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                });
                self.left -= cost;
            }
            StreamEvent::Content(block) if cost <= self.left => {
                content.push(block.clone());
                self.left -= cost;
            }
            _ => {
                self.truncated = true;
                self.left = 0;
            }
        }
    }
    pub(crate) fn into_content(self) -> Option<Vec<ContentBlock>> {
        self.content
    }
    pub(crate) fn truncation(&self) -> Option<usize> {
        self.truncated.then_some(self.total)
    }
}

#[derive(Default)]
pub(crate) struct FrameBuffer {
    bytes: Vec<u8>,
    start: usize,
    scan_from: usize,
}
impl FrameBuffer {
    /// Consume only enough of a network chunk to finish the next frame. A big
    /// chunk containing many legal frames is not itself an oversized frame.
    pub(crate) fn next(&mut self, input: &mut &[u8]) -> Result<Option<String>, &'static str> {
        loop {
            let boundary = (self.scan_from..self.bytes.len()).find_map(|index| {
                let tail = &self.bytes[index..];
                if tail.starts_with(b"\n\n") {
                    Some((index, 2))
                } else if tail.starts_with(b"\r\n\r\n") {
                    Some((index, 4))
                } else {
                    None
                }
            });
            if let Some((end, separator)) = boundary {
                if end - self.start > BODY_LIMIT {
                    return Err(FRAME_ERROR);
                }
                let frame =
                    String::from_utf8_lossy(&self.bytes[self.start..end]).replace("\r\n", "\n");
                self.start = end + separator;
                self.scan_from = self.start;
                return Ok(Some(frame));
            }
            if self.start > 0 {
                self.bytes.drain(..self.start);
                self.scan_from -= self.start;
                self.start = 0;
            }
            let separator_prefix = [b"\r\n\r".as_slice(), b"\r\n", b"\r", b"\n"]
                .into_iter()
                .find(|suffix| self.bytes.ends_with(suffix))
                .map_or(0, |suffix| suffix.len());
            if self.bytes.len() - separator_prefix > BODY_LIMIT {
                return Err(FRAME_ERROR);
            }
            self.scan_from = self.bytes.len().saturating_sub(3);
            if input.is_empty() {
                return Ok(None);
            }
            let take = input.len().min(BODY_LIMIT + 4 - self.bytes.len());
            self.bytes.extend_from_slice(&input[..take]);
            *input = &input[take..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_capture_retains_neither_text_nor_tools() {
        let mut capture = ContentCapture::new(false);
        for event in [
            StreamEvent::Delta("not retained".into()),
            StreamEvent::ToolCallStart {
                index: 0,
                id: "call".into(),
                name: "tool".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "arguments".into(),
            },
        ] {
            capture.record(&event);
        }
        assert!(capture.calls.is_empty());
        assert!(capture.into_content().is_none());
    }
    #[test]
    fn capture_uses_one_utf8_budget_across_text_and_tools() {
        let mut capture = ContentCapture::new(true);
        capture.left = 520;
        capture.record(&StreamEvent::ToolCallStart {
            index: 2,
            id: "c".into(),
            name: "t".into(),
        });
        capture.record(&StreamEvent::ToolCallDelta {
            index: 2,
            arguments: "界".repeat(90),
        });
        capture.record(&StreamEvent::Delta("not kept".into()));
        assert!(capture.truncation().is_some());
        assert_eq!(
            capture.into_content().unwrap(),
            vec![ContentBlock::ToolCall {
                id: "c".into(),
                name: "t".into(),
                arguments: "界".repeat(87)
            }]
        );
    }
    #[test]
    fn framing_limits_individual_frames_not_coalesced_chunks() {
        let input = "data: small\r\n\r\n".repeat(80_000);
        let mut remaining = input.as_bytes();
        let mut buffer = FrameBuffer::default();
        let mut count = 0;
        while let Some(frame) = buffer.next(&mut remaining).unwrap() {
            assert_eq!(frame, "data: small");
            count += 1;
        }
        assert_eq!(count, 80_000);
        let oversized = vec![b'x'; BODY_LIMIT + 4];
        assert_eq!(buffer.next(&mut oversized.as_slice()), Err(FRAME_ERROR));
    }
    #[test]
    fn content_blocks_cannot_reset_the_log_budget() {
        let mut capture = ContentCapture::new(true);
        capture.left = 270;
        capture.record(&StreamEvent::Content(ContentBlock::Audio {
            data: "1234567890".into(),
            media_type: "wav".into(),
        }));
        capture.record(&StreamEvent::Content(ContentBlock::File {
            url: None,
            data: Some("not retained".into()),
            media_type: None,
            filename: None,
            file_id: None,
        }));
        assert!(capture.truncation().is_some());
        assert_eq!(
            capture.into_content().unwrap(),
            vec![ContentBlock::Audio {
                data: "1234567890".into(),
                media_type: "wav".into()
            }]
        );
    }
    #[test]
    fn responses_encoder_bounds_text_and_tools_together_and_stops_after_failure() {
        let mut encoder = crate::responses::StreamEncoder::new("id".into(), "model".into());
        let text = "x".repeat(BODY_LIMIT);
        for _ in 0..4 {
            let output = encoder.encode(&[StreamEvent::Delta(text.clone())]);
            assert!(output.contains("response.output_text.delta"));
        }
        let failed = encoder.encode(&[
            StreamEvent::ToolCallStart {
                index: 0,
                id: "call".into(),
                name: "tool".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "y".repeat(BODY_LIMIT * 2),
            },
            StreamEvent::Stop(crate::protocol::FinishReason::Stop),
        ]);
        assert!(failed.contains("response.failed"));
        assert!(failed.contains("retention budget"));
        assert!(!failed.contains("response.completed"));
        assert!(!failed.contains(&"y".repeat(32)));
        assert!(failed.contains("\"output_text\""));
        assert!(failed.contains(&"x".repeat(32)));
        assert!(
            encoder
                .encode(&[StreamEvent::Delta("late".into())])
                .is_empty()
        );
    }
    #[test]
    fn frame_limit_accepts_split_separators_but_rejects_one_excess_payload_byte() {
        for separator in [b"\n\n".as_slice(), b"\r\n\r\n"] {
            let mut buffer = FrameBuffer::default();
            let payload = vec![b'x'; BODY_LIMIT];
            assert_eq!(buffer.next(&mut payload.as_slice()), Ok(None));
            for byte in &separator[..separator.len() - 1] {
                assert_eq!(buffer.next(&mut [*byte].as_slice()), Ok(None));
            }
            let mut last_byte = &separator[separator.len() - 1..];
            assert_eq!(
                buffer.next(&mut last_byte).unwrap().unwrap().len(),
                BODY_LIMIT
            );
        }
        let mut buffer = FrameBuffer::default();
        let payload = vec![b'x'; BODY_LIMIT + 1];
        assert_eq!(buffer.next(&mut payload.as_slice()), Err(FRAME_ERROR));
    }
}
