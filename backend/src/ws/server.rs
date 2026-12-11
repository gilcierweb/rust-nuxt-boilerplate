#![allow(dead_code)]

use actix::Recipient;
use actix::prelude::*;
use actix_web::HttpRequest;
use actix_web::http::header::SEC_WEBSOCKET_PROTOCOL;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

const WS_PROTOCOL: &str = "boilerplate-ws";
const WS_AUTH_PROTOCOL_PREFIX: &str = "auth.";

/// WebSocket connection limits configuration.
///
/// # Defaults
/// - `max_connections_per_ip`: 10 — prevents a single IP from exhausting file descriptors
/// - `max_global_connections`: 10_000 — hard cap on total concurrent WebSocket connections
/// - `heartbeat_interval_secs`: 30 — ping interval in seconds
/// - `client_timeout_secs`: 60 — max time without a pong before disconnecting
#[derive(Clone, Debug)]
pub struct WsLimits {
    pub max_connections_per_ip: usize,
    pub max_global_connections: usize,
    pub heartbeat_interval_secs: u64,
    pub client_timeout_secs: u64,
}

impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_connections_per_ip: 10,
            max_global_connections: 10_000,
            heartbeat_interval_secs: 30,
            client_timeout_secs: 60,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectionInfo {
    pub profile_id: Uuid,
    pub username: String,
    pub room: Option<String>,
    pub addr: Recipient<WsMessage>,
    pub ip: String,
}

impl Serialize for ConnectionInfo {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ConnectionInfo", 4)?;
        state.serialize_field("profile_id", &self.profile_id)?;
        state.serialize_field("username", &self.username)?;
        state.serialize_field("room", &self.room)?;
        state.serialize_field("ip", &self.ip)?;
        state.end()
    }
}

#[derive(Deserialize)]
struct ConnectionInfoMeta {
    profile_id: Uuid,
    username: String,
    room: Option<String>,
    ip: String,
}

impl<'de> Deserialize<'de> for ConnectionInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let meta = ConnectionInfoMeta::deserialize(deserializer)?;
        Ok(Self {
            profile_id: meta.profile_id,
            username: meta.username,
            room: meta.room,
            addr: {
                struct Dummy;
                impl actix::Actor for Dummy {
                    type Context = actix::Context<Self>;
                }
                impl actix::Handler<WsMessage> for Dummy {
                    type Result = ();
                    fn handle(&mut self, _: WsMessage, _: &mut Self::Context) {}
                }
                let addr: actix::Addr<Dummy> = Dummy.start();
                addr.recipient()
            },
            ip: meta.ip,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresenceInfo {
    pub active_connections: usize,
    pub last_seen_at: Option<time::OffsetDateTime>,
}

/// WebSocket message types
#[derive(Message, Clone, Debug, Serialize, Deserialize)]
#[rtype(result = "()")]
pub struct WsMessage {
    pub msg_type: String,
    pub payload: serde_json::Value,
    pub sender: Option<String>,
    pub timestamp: i64,
}

impl WsMessage {
    pub fn new(msg_type: &str, payload: serde_json::Value) -> Self {
        Self {
            msg_type: msg_type.to_string(),
            payload,
            sender: None,
            timestamp: OffsetDateTime::now_utc().unix_timestamp(),
        }
    }

    pub fn chat(content: &str, sender: &str) -> Self {
        let payload = serde_json::json!({
            "content": content,
            "sender": sender,
        });
        let mut msg = Self::new("chat", payload);
        msg.sender = Some(sender.to_string());
        msg
    }

    pub fn live_status(stream_id: &str, is_live: bool, viewer_count: i32) -> Self {
        let payload = serde_json::json!({
            "stream_id": stream_id,
            "is_live": is_live,
            "viewer_count": viewer_count,
        });
        Self::new("live_status", payload)
    }

    pub fn notification(title: &str, message: &str) -> Self {
        let payload = serde_json::json!({
            "title": title,
            "message": message,
        });
        Self::new("notification", payload)
    }
}

pub(crate) fn extract_ws_protocol_token(req: &HttpRequest) -> Option<String> {
    req.headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| {
            header
                .split(',')
                .map(str::trim)
                .find_map(|value| value.strip_prefix(WS_AUTH_PROTOCOL_PREFIX))
        })
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use actix_web::http::header::SEC_WEBSOCKET_PROTOCOL;
    use actix_web::test::TestRequest;

    use super::{WS_PROTOCOL, WsMessage, extract_ws_protocol_token};

    #[test]
    fn extracts_websocket_token_from_subprotocol_header() {
        let req = TestRequest::default()
            .insert_header((
                SEC_WEBSOCKET_PROTOCOL,
                format!("{}, auth.test-token", WS_PROTOCOL),
            ))
            .to_http_request();

        assert_eq!(
            extract_ws_protocol_token(&req).as_deref(),
            Some("test-token")
        );
    }

    #[test]
    fn ignores_missing_auth_subprotocol() {
        let req = TestRequest::default()
            .insert_header((SEC_WEBSOCKET_PROTOCOL, WS_PROTOCOL))
            .to_http_request();

        assert!(extract_ws_protocol_token(&req).is_none());
    }

    #[test]
    fn ws_message_chat_factory() {
        let msg = WsMessage::chat("hello", "user1");
        assert_eq!(msg.msg_type, "chat");
        assert_eq!(msg.payload["content"], "hello");
        assert_eq!(msg.payload["sender"], "user1");
    }

    #[test]
    fn ws_message_notification_factory() {
        let msg = WsMessage::notification("Title", "Body");
        assert_eq!(msg.msg_type, "notification");
        assert_eq!(msg.payload["title"], "Title");
        assert_eq!(msg.payload["message"], "Body");
    }

    #[test]
    fn ws_message_live_status_factory() {
        let msg = WsMessage::live_status("stream-1", true, 42);
        assert_eq!(msg.msg_type, "live_status");
        assert_eq!(msg.payload["stream_id"], "stream-1");
        assert_eq!(msg.payload["is_live"], true);
        assert_eq!(msg.payload["viewer_count"], 42);
    }

    #[test]
    fn ws_message_new_sets_timestamp() {
        let msg = WsMessage::new("test", serde_json::json!({}));
        assert!(msg.timestamp > 0);
        assert_eq!(msg.msg_type, "test");
        assert!(msg.sender.is_none());
    }
}
