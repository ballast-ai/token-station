//! Correlate Claude Code session metadata with the message delivered at the gateway.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use token_station_metrics::RequestRecord;

use crate::sse::SseFrameDecoder;

pub(crate) fn tracks_record(record: &RequestRecord) -> bool {
    record.agent_id.as_deref() == Some("claude-code") && record.protocol == "anthropic-messages"
}

pub(crate) fn translated_message_id(record: &RequestRecord, sequence: u64) -> String {
    if tracks_record(record) {
        format!("msg_token_station_{}", record.request_id)
    } else {
        format!("msg_token_station_{sequence}")
    }
}

pub(crate) fn message_digest(id: &str, model: &str) -> Option<String> {
    let valid_id = id.len() >= 4
        && id.len() <= 160
        && id != "msg_token_station"
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':'));
    let valid_model = !model.is_empty()
        && model.len() <= 256
        && model.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/' | b'@' | b'+')
        });
    (valid_id && valid_model).then(|| {
        let mut digest = Sha256::new();
        digest.update(id.as_bytes());
        digest.update([0]);
        digest.update(model.as_bytes());
        format!("v2:{:x}", digest.finalize())
    })
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: &'a str,
    model: &'a str,
}

#[derive(Deserialize)]
struct MessageStart<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    message: Message<'a>,
}

pub(crate) struct DeliveredMessage {
    decoder: SseFrameDecoder,
    remaining: usize,
    digest: Option<String>,
}

impl DeliveredMessage {
    pub(crate) fn new() -> Self {
        Self {
            decoder: SseFrameDecoder::default(),
            remaining: 1024 * 1024,
            digest: None,
        }
    }

    pub(crate) fn observe_json(&mut self, status: u16, body: &str) {
        if (200..300).contains(&status)
            && body.len() <= self.remaining
            && let Ok(message) = serde_json::from_str::<Message<'_>>(body)
            && message.kind == "message"
        {
            self.digest = message_digest(message.id, message.model);
        }
    }

    pub(crate) fn observe_stream(&mut self, chunk: &str) {
        if self.digest.is_some() || chunk.len() > self.remaining {
            self.remaining = 0;
            return;
        }
        self.remaining -= chunk.len();
        let Ok(frames) = self.decoder.push(chunk.as_bytes()) else {
            self.remaining = 0;
            return;
        };
        for frame in frames {
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(event) = serde_json::from_str::<MessageStart<'_>>(&data)
                && event.kind == "message_start"
                && event.message.kind == "message"
            {
                self.digest = message_digest(event.message.id, event.message.model);
                return;
            }
        }
    }

    pub(crate) fn take_digest(&mut self) -> Option<String> {
        self.digest.take()
    }
}

#[cfg(test)]
mod tests {
    use super::{DeliveredMessage, message_digest};

    #[test]
    fn correlation_uses_the_delivered_message_id_and_model_in_json_and_split_sse() {
        let mut json = DeliveredMessage::new();
        json.observe_json(
            200,
            r#"{"type":"message","id":"msg_real","model":"claude-test","content":[{"id":"not_the_message"}]}"#,
        );
        assert_eq!(
            json.take_digest(),
            message_digest("msg_real", "claude-test")
        );
        let mut stream = DeliveredMessage::new();
        stream.observe_stream("event: message_start\r\ndata: {\"type\":\"message_start\",");
        stream.observe_stream("\"message\":{\"type\":\"message\",\"id\":\"msg_real\",\"model\":\"claude-other\"}}\r\n\r\n");
        let stream_digest = stream.take_digest();
        assert_eq!(stream_digest, message_digest("msg_real", "claude-other"));
        assert_ne!(stream_digest, message_digest("msg_real", "claude-test"));
        assert!(message_digest("msg with spaces", "claude-test").is_none());
        assert!(message_digest("msg_real", "").is_none());
    }
}
