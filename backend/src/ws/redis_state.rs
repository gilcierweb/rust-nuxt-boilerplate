use std::collections::HashMap;
use std::sync::Arc;

use actix::Recipient;
use deadpool_redis::Pool;
use futures_util::StreamExt;
use redis::{AsyncCommands, cmd};
use time::OffsetDateTime;
use tokio::sync::Mutex as TokioMutex;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::errors::{AppError, AppResult};
use crate::ws::server::{ConnectionInfo, PresenceInfo, WsLimits, WsMessage};

const WS_CONN_PREFIX: &str = "ws:conn:";
const WS_CONN_INDEX: &str = "ws:conn:index";
const WS_USER_CONN_PREFIX: &str = "ws:user:";
const WS_ROOM_PREFIX: &str = "ws:room:";
const WS_IP_PREFIX: &str = "ws:ip:";
const WS_GLOBAL_COUNT: &str = "ws:global:count";
const WS_PRESENCE_PREFIX: &str = "ws:presence:";
const WS_PUBSUB_CHANNEL: &str = "ws:broadcast";

/// HMAC-SHA256 of an envelope under its domain prefix, hex encoded.
fn envelope_signature(secret: &str, inner_json: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"ws-pubsub-v1:");
    mac.update(inner_json.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// A locally-tracked WebSocket connection (this instance only).
struct LocalConn {
    addr: Recipient<WsMessage>,
    profile_id: Uuid,
    room: Option<String>,
}

/// Redis-backed WebSocket state for distributed deployments.
///
/// Architecture:
/// - Redis stores global state: connection metadata, presence, IP limits
/// - Each instance keeps a local `HashMap<conn_id, Recipient>` for message delivery
/// - Redis Pub/Sub broadcasts envelopes; each instance filters and delivers locally
#[derive(Clone)]
pub struct WsRedisState {
    pool: Pool,
    pub limits: WsLimits,
    local_connections: Arc<TokioMutex<HashMap<String, LocalConn>>>,
    trusted_proxies: Vec<ipnet::IpNet>,
    envelope_secret: Option<String>,
}

impl WsRedisState {
    pub fn new(pool: Pool, limits: WsLimits) -> Self {
        Self {
            pool,
            limits,
            local_connections: Arc::new(TokioMutex::new(HashMap::new())),
            trusted_proxies: Vec::new(),
            envelope_secret: None,
        }
    }

    /// The shared secret every instance signs its Pub/Sub envelopes with.
    /// With one configured, envelopes that do not carry a valid signature
    /// are dropped on receipt, so a publisher without the secret (a
    /// lesser Redis client, a compromised neighbour) cannot forge
    /// presence, broadcast or direct messages into local sockets. An
    /// empty secret never installs: an empty HMAC key is public knowledge.
    pub fn with_envelope_secret(mut self, secret: String) -> Self {
        if !secret.trim().is_empty() {
            self.envelope_secret = Some(secret);
        }
        self
    }

    /// Proxies whose forwarded headers the handshake may trust when it
    /// resolves the client IP (empty means: only the peer address).
    pub fn with_trusted_proxies(mut self, trusted_proxies: Vec<ipnet::IpNet>) -> Self {
        self.trusted_proxies = trusted_proxies;
        self
    }

    pub fn trusted_proxies(&self) -> &[ipnet::IpNet] {
        &self.trusted_proxies
    }

    pub fn with_default_limits(pool: Pool) -> Self {
        Self::new(pool, WsLimits::default())
    }

    // ------------------------------------------------------------------
    // Local connection registry
    // ------------------------------------------------------------------

    /// Register a local actor address so Pub/Sub messages can be delivered to it.
    pub async fn register_local(
        &self,
        conn_id: &str,
        addr: Recipient<WsMessage>,
        profile_id: Uuid,
        room: Option<String>,
    ) {
        let mut map = self.local_connections.lock().await;
        map.insert(
            conn_id.to_string(),
            LocalConn {
                addr,
                profile_id,
                room,
            },
        );
    }

    /// Unregister a local actor address.
    pub async fn unregister_local(&self, conn_id: &str) {
        let mut map = self.local_connections.lock().await;
        map.remove(conn_id);
    }

    /// Update the room for a local connection.
    pub async fn update_local_room(&self, conn_id: &str, room: Option<String>) {
        let mut map = self.local_connections.lock().await;
        if let Some(conn) = map.get_mut(conn_id) {
            conn.room = room;
        }
    }

    // ------------------------------------------------------------------
    // Connection limits (Redis-backed)
    // ------------------------------------------------------------------

    /// Check connection limits using Redis atomic operations
    pub async fn check_connection_limits(&self, ip: &str) -> AppResult<()> {
        let _span = tracing::debug_span!("ws.redis.check_limits", ip = %ip).entered();
        let mut conn = self.get_conn().await?;

        let global_count: usize = conn.get(WS_GLOBAL_COUNT).await.unwrap_or(0);
        if global_count >= self.limits.max_global_connections {
            return Err(AppError::Forbidden(
                t!("ws.connection_limit_global").into_owned(),
            ));
        }

        let ip_key = format!("{}{}", WS_IP_PREFIX, ip);
        let ip_count: usize = conn.get(&ip_key).await.unwrap_or(0);
        if ip_count >= self.limits.max_connections_per_ip {
            return Err(AppError::Forbidden(
                t!("ws.connection_limit_ip").into_owned(),
            ));
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Redis connection metadata (global state)
    // ------------------------------------------------------------------

    /// Store connection metadata in Redis and register locally.
    pub async fn add_connection(
        &self,
        conn_id: String,
        info: ConnectionInfo,
        addr: Recipient<WsMessage>,
    ) -> AppResult<bool> {
        let _span = tracing::info_span!("ws.redis.add_connection", conn_id = %conn_id, profile_id = %info.profile_id).entered();
        let ip = info.ip.clone();
        let profile_id = info.profile_id;
        let room = info.room.clone();

        let conn_key = format!("{}{}", WS_CONN_PREFIX, conn_id);
        let user_conn_key = format!("{}{}:conns", WS_USER_CONN_PREFIX, profile_id);
        let room_label = room.clone().unwrap_or_else(|| "default".to_string());
        let room_key = format!("{}{}:conns", WS_ROOM_PREFIX, room_label);
        let ip_key = format!("{}{}", WS_IP_PREFIX, ip);

        let conn_data = serde_json::to_string(&info).map_err(|e| {
            AppError::Internal(format!("Failed to serialize connection info: {}", e))
        })?;

        let presence_key = format!("{}{}", WS_PRESENCE_PREFIX, profile_id);

        // One Lua script gates every counter on the connection key being
        // newly created and enforces the global/per-IP limits atomically
        // (returning -1/-2), so concurrent registrations cannot overshoot
        // `check_connection_limits`. The actor re-registers on connect and on every
        // join_room with the same conn_id: without the gate each repeat
        // leaked one global/IP/presence count that removal never repaid.
        // A repeat only moves the room membership to the new room.
        const ADD_CONNECTION_LUA: &str = "local exists = redis.call('EXISTS', KEYS[1])\n            if exists == 1 then\n            local old_room = redis.call('HGET', KEYS[1], 'room')\n            if old_room and old_room ~= ARGV[4] then\n            redis.call('SREM', ARGV[6] .. old_room .. ':conns', ARGV[5])\n            end\n            redis.call('HSET', KEYS[1], 'data', ARGV[1], 'room', ARGV[4])\n            redis.call('SADD', KEYS[4], ARGV[5])\n            redis.call('EXPIRE', KEYS[1], 86400)\n            redis.call('EXPIRE', KEYS[4], 86400)\n            return 0\n            end\n            if tonumber(redis.call('GET', KEYS[6]) or 0) >= tonumber(ARGV[7]) then return -1 end\n            if tonumber(redis.call('GET', KEYS[5]) or 0) >= tonumber(ARGV[8]) then return -2 end\n            redis.call('HSET', KEYS[1], 'data', ARGV[1], 'profile_id', ARGV[2], 'ip', ARGV[3], 'room', ARGV[4])\n            redis.call('EXPIRE', KEYS[1], 86400)\n            redis.call('SADD', KEYS[2], ARGV[5])\n            redis.call('SADD', KEYS[3], ARGV[5])\n            redis.call('SADD', KEYS[4], ARGV[5])\n            redis.call('INCR', KEYS[6])\n            redis.call('INCR', KEYS[5])\n            redis.call('EXPIRE', KEYS[3], 86400)\n            redis.call('EXPIRE', KEYS[4], 86400)\n            redis.call('EXPIRE', KEYS[5], 86400)\n            local count = redis.call('HINCRBY', KEYS[7], 'active_connections', 1)\n            redis.call('EXPIRE', KEYS[7], 86400)\n            return count";

        let mut conn = self.get_conn().await?;
        let presence_count: i64 = redis::cmd("EVAL")
            .arg(ADD_CONNECTION_LUA)
            .arg(7)
            .arg(&conn_key)
            .arg(WS_CONN_INDEX)
            .arg(&user_conn_key)
            .arg(&room_key)
            .arg(&ip_key)
            .arg(WS_GLOBAL_COUNT)
            .arg(&presence_key)
            .arg(&conn_data)
            .arg(profile_id.to_string())
            .arg(&ip)
            .arg(&room_label)
            .arg(&conn_id)
            .arg(WS_ROOM_PREFIX)
            .arg(self.limits.max_global_connections)
            .arg(self.limits.max_connections_per_ip)
            .query_async::<i64>(&mut conn)
            .await
            .map_err(|e| AppError::Internal(format!("Redis registration failed: {}", e)))?;

        // The script enforces the limits atomically with the counters: a
        // racy pre-check alone lets concurrent registrations overshoot.
        if presence_count == -1 || presence_count == -2 {
            let message_key = if presence_count == -1 {
                "ws.connection_limit_global"
            } else {
                "ws.connection_limit_ip"
            };
            return Err(AppError::Forbidden(t!(message_key).into_owned()));
        }

        // Register locally
        self.register_local(&conn_id, addr, profile_id, room).await;

        let is_first = presence_count == 1;
        if is_first {
            self.publish_presence_change(profile_id, true, None).await?;
        }

        Ok(is_first)
    }

    /// Remove connection metadata from Redis and unregister locally.
    pub async fn remove_connection(&self, conn_id: &str) -> AppResult<()> {
        let _span = tracing::info_span!("ws.redis.remove_connection", conn_id = %conn_id).entered();
        // Unregister locally first
        self.unregister_local(conn_id).await;

        let mut conn = self.get_conn().await?;
        let conn_key = format!("{}{}", WS_CONN_PREFIX, conn_id);

        let info_json: Option<String> = conn.hget(&conn_key, "data").await.ok().flatten();
        let Some(info_json) = info_json else {
            return Ok(());
        };

        let info: ConnectionInfo = serde_json::from_str(&info_json)
            .map_err(|e| AppError::Internal(format!("Failed to deserialize connection: {}", e)))?;

        let profile_id = info.profile_id;
        let ip = info.ip.clone();
        let room_label = info.room.clone().unwrap_or_else(|| "default".to_string());
        let user_conn_key = format!("{}{}:conns", WS_USER_CONN_PREFIX, profile_id);
        let room_key = format!("{}{}:conns", WS_ROOM_PREFIX, room_label);
        let ip_key = format!("{}{}", WS_IP_PREFIX, ip);

        let mut pipe = redis::pipe();
        pipe.cmd("DEL")
            .arg(&conn_key)
            .cmd("SREM")
            .arg(WS_CONN_INDEX)
            .arg(conn_id)
            .cmd("SREM")
            .arg(&user_conn_key)
            .arg(conn_id)
            .cmd("SREM")
            .arg(&room_key)
            .arg(conn_id)
            .cmd("DECR")
            .arg(WS_GLOBAL_COUNT)
            .cmd("DECR")
            .arg(&ip_key)
            .cmd("EXPIRE")
            .arg(&ip_key)
            .arg(3600);

        let mut conn = self.get_conn().await?;
        pipe.query_async::<()>(&mut conn)
            .await
            .map_err(|e| AppError::Internal(format!("Redis pipeline failed: {}", e)))?;

        let is_last = self.decrement_user_connections(profile_id).await?;
        if is_last {
            self.publish_presence_change(profile_id, false, Some(OffsetDateTime::now_utc()))
                .await?;
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Presence (Redis-backed)
    // ------------------------------------------------------------------

    async fn decrement_user_connections(&self, profile_id: Uuid) -> AppResult<bool> {
        let _span =
            tracing::debug_span!("ws.redis.user_conn_decr", profile_id = %profile_id).entered();
        let mut conn = self.get_conn().await?;
        let presence_key = format!("{}{}", WS_PRESENCE_PREFIX, profile_id);

        let count: isize = conn
            .hincr(&presence_key, "active_connections", -1)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to decrement connections: {}", e)))?;

        if count <= 0 {
            conn.hset::<&str, &str, i32, usize>(&presence_key, "active_connections", 0)
                .await
                .ok();
            let _: bool = conn
                .expire::<&str, bool>(&presence_key, 3600)
                .await
                .unwrap_or(false);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn get_presence(&self, profile_id: Uuid) -> AppResult<PresenceInfo> {
        let mut conn = self.get_conn().await?;
        let presence_key = format!("{}{}", WS_PRESENCE_PREFIX, profile_id);

        let active_connections: usize = conn
            .hget(&presence_key, "active_connections")
            .await
            .unwrap_or(0);

        let last_seen_at: Option<OffsetDateTime> = conn
            .hget(&presence_key, "last_seen_at")
            .await
            .ok()
            .flatten()
            .and_then(|s: String| {
                time::OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339).ok()
            });

        Ok(PresenceInfo {
            active_connections,
            last_seen_at,
        })
    }

    pub async fn is_user_online(&self, profile_id: Uuid) -> AppResult<bool> {
        let presence = self.get_presence(profile_id).await?;
        Ok(presence.active_connections > 0)
    }

    // ------------------------------------------------------------------
    // Pub/Sub publishing (all instances receive)
    // ------------------------------------------------------------------

    async fn publish_presence_change(
        &self,
        profile_id: Uuid,
        is_online: bool,
        last_seen_at: Option<OffsetDateTime>,
    ) -> AppResult<()> {
        let envelope = serde_json::json!({
            "type": "presence_changed",
            "profile_id": profile_id.to_string(),
            "is_online": is_online,
            "last_seen_at": last_seen_at.map(|dt| dt.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()),
        });

        self.publish_envelope(&envelope).await
    }

    pub async fn broadcast_to_all(&self, message: &WsMessage) -> AppResult<()> {
        let envelope = serde_json::json!({
            "type": "broadcast",
            "payload": message,
        });
        self.publish_envelope(&envelope).await
    }

    pub async fn send_to_user(&self, profile_id: Uuid, message: &WsMessage) -> AppResult<()> {
        let envelope = serde_json::json!({
            "type": "direct",
            "target_user": profile_id.to_string(),
            "payload": message,
        });
        self.publish_envelope(&envelope).await
    }

    pub async fn broadcast_to_room(&self, room: &str, message: &WsMessage) -> AppResult<()> {
        let envelope = serde_json::json!({
            "type": "room",
            "target_room": room,
            "payload": message,
        });
        self.publish_envelope(&envelope).await
    }

    pub async fn broadcast_to_room_except(
        &self,
        room: &str,
        excluded_profile_id: Uuid,
        message: &WsMessage,
    ) -> AppResult<()> {
        let envelope = serde_json::json!({
            "type": "room_except",
            "target_room": room,
            "excluded_user": excluded_profile_id.to_string(),
            "payload": message,
        });
        self.publish_envelope(&envelope).await
    }

    /// Wrap an envelope with its HMAC-SHA256 signature (hex), or return it
    /// bare when no envelope secret is configured. The MAC covers the
    /// exact inner JSON string under a domain prefix, so the signature
    /// cannot be lifted into another protocol.
    fn sign_envelope(&self, inner_json: &str) -> String {
        let Some(secret) = &self.envelope_secret else {
            return inner_json.to_string();
        };
        let signature = envelope_signature(secret, inner_json);
        serde_json::json!({ "sig": signature, "envelope": inner_json }).to_string()
    }

    /// Unwrap a received payload: with a secret configured, only a
    /// correctly signed wrapper passes; without one, the legacy bare
    /// envelope is accepted as-is.
    fn verify_and_unwrap(&self, payload: &str) -> Option<String> {
        let Some(secret) = &self.envelope_secret else {
            return Some(payload.to_string());
        };
        let outer: serde_json::Value = serde_json::from_str(payload).ok()?;
        let signature = outer.get("sig")?.as_str()?;
        let inner = outer.get("envelope")?.as_str()?;
        let expected = envelope_signature(secret, inner);
        if crate::utils::constant_time::constant_time_eq_hex(&expected, signature) {
            Some(inner.to_string())
        } else {
            None
        }
    }

    async fn publish_envelope(&self, envelope: &serde_json::Value) -> AppResult<()> {
        let _span = tracing::debug_span!("ws.redis.publish", channel = WS_PUBSUB_CHANNEL).entered();
        let inner = serde_json::to_string(envelope).map_err(|e| {
            AppError::Internal(format!("Failed to serialize Pub/Sub envelope: {}", e))
        })?;
        let payload = self.sign_envelope(&inner);

        let mut conn = self.get_conn().await?;
        let _: usize = conn
            .publish(WS_PUBSUB_CHANNEL, &payload)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to publish to Pub/Sub: {}", e)))?;

        Ok(())
    }

    // ------------------------------------------------------------------
    // Pub/Sub receiving (this instance only)
    // ------------------------------------------------------------------

    /// Handle incoming Pub/Sub message: parse envelope and deliver to local actors.
    pub async fn handle_pubsub_message(&self, payload: &str) -> AppResult<()> {
        let _span = tracing::debug_span!("ws.handle_pubsub").entered();
        // A publisher without the envelope secret cannot forge presence,
        // broadcast or direct messages into local sockets: drop the
        // envelope quietly (the next legitimate one still arrives).
        let Some(inner) = self.verify_and_unwrap(payload) else {
            warn!(
                event = "ws.pubsub.unverified_envelope_dropped",
                "dropping a Pub/Sub envelope without a valid signature"
            );
            return Ok(());
        };
        let envelope: serde_json::Value = serde_json::from_str(&inner)
            .map_err(|e| AppError::Internal(format!("Failed to parse Pub/Sub envelope: {}", e)))?;

        let msg_type = envelope.get("type").and_then(|v| v.as_str()).unwrap_or("");

        let payload_val = match envelope.get("payload") {
            Some(p) => p,
            None => return Ok(()),
        };

        let ws_message: WsMessage = serde_json::from_value(payload_val.clone())
            .map_err(|e| AppError::Internal(format!("Failed to deserialize WsMessage: {}", e)))?;

        match msg_type {
            "presence_changed" => {
                debug!("Received presence change from another instance");
            },
            "broadcast" => {
                let conns = self.local_connections.lock().await;
                for local in conns.values() {
                    let _ = local.addr.try_send(ws_message.clone());
                }
            },
            "direct" => {
                let target_user = envelope
                    .get("target_user")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok());
                if let Some(target) = target_user {
                    let conns = self.local_connections.lock().await;
                    for local in conns.values() {
                        if local.profile_id == target {
                            let _ = local.addr.try_send(ws_message.clone());
                        }
                    }
                }
            },
            "room" => {
                let target_room = envelope.get("target_room").and_then(|v| v.as_str());
                if let Some(room) = target_room {
                    let conns = self.local_connections.lock().await;
                    for local in conns.values() {
                        if local.room.as_deref() == Some(room) {
                            let _ = local.addr.try_send(ws_message.clone());
                        }
                    }
                }
            },
            "room_except" => {
                let target_room = envelope.get("target_room").and_then(|v| v.as_str());
                let excluded_user = envelope
                    .get("excluded_user")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok());
                if let (Some(room), Some(excluded)) = (target_room, excluded_user) {
                    let conns = self.local_connections.lock().await;
                    for local in conns.values() {
                        if local.room.as_deref() == Some(room) && local.profile_id != excluded {
                            let _ = local.addr.try_send(ws_message.clone());
                        }
                    }
                }
            },
            _ => {
                debug!("Received unknown Pub/Sub message type: {}", msg_type);
            },
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    pub async fn total_connections(&self) -> AppResult<usize> {
        let mut conn = self.get_conn().await?;
        let count: usize = conn.get(WS_GLOBAL_COUNT).await.unwrap_or(0);
        Ok(count)
    }

    pub async fn update_last_seen(&self, profile_id: Uuid) -> AppResult<()> {
        let mut conn = self.get_conn().await?;
        let presence_key = format!("{}{}", WS_PRESENCE_PREFIX, profile_id);
        let now = OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();

        cmd("HSET")
            .arg(&presence_key)
            .arg("last_seen_at")
            .arg(&now)
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to update last seen: {}", e)))?;

        let _: bool = conn
            .expire::<&str, bool>(&presence_key, 86400)
            .await
            .unwrap_or(false);

        Ok(())
    }

    // ------------------------------------------------------------------
    // Internal
    // ------------------------------------------------------------------

    async fn get_conn(&self) -> AppResult<deadpool_redis::Connection> {
        self.pool
            .get()
            .await
            .map_err(|e| AppError::Internal(format!("Failed to get Redis connection: {}", e)))
    }
}

/// Background task: subscribe to Redis Pub/Sub and deliver to local actors.
pub async fn run_pubsub_listener(state: Arc<WsRedisState>, redis_url: &str) -> AppResult<()> {
    let client = redis::Client::open(redis_url)
        .map_err(|e| AppError::Internal(format!("Failed to create Redis client: {}", e)))?;

    let mut pubsub = client
        .get_async_pubsub()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create PubSub: {}", e)))?;

    pubsub
        .subscribe(WS_PUBSUB_CHANNEL)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to subscribe to channel: {}", e)))?;

    info!(
        "WebSocket Pub/Sub listener started on channel {}",
        WS_PUBSUB_CHANNEL
    );

    let mut on_message = pubsub.on_message();
    while let Some(msg) = on_message.next().await {
        if let Ok(payload) = msg.get_payload::<String>() {
            let _span = tracing::debug_span!("ws.redis.pubsub.message").entered();
            if let Err(e) = state.handle_pubsub_message(&payload).await {
                error!("Error handling Pub/Sub message: {}", e);
            }
        }
    }

    warn!("Pub/Sub channel closed, restarting listener");
    Ok(())
}

#[cfg(test)]
mod tests {
    use actix::Actor;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn test_redis_key_prefixes() {
        assert_eq!(WS_CONN_PREFIX, "ws:conn:");
        assert_eq!(WS_PUBSUB_CHANNEL, "ws:broadcast");
    }

    #[actix_web::test]
    async fn test_connection_info_serialization_skips_addr() {
        let info = ConnectionInfo {
            profile_id: Uuid::new_v4(),
            username: "test_user".to_string(),
            room: Some("room1".to_string()),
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
            ip: "127.0.0.1".to_string(),
        };

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("test_user"));
        assert!(!json.contains("addr"));

        let deserialized: ConnectionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(info.username, deserialized.username);
        assert_eq!(info.profile_id, deserialized.profile_id);
        assert_eq!(info.ip, deserialized.ip);
    }

    #[actix_web::test]
    async fn test_register_and_unregister_local() {
        struct Dummy;

        impl actix::Actor for Dummy {
            type Context = actix::Context<Self>;
        }

        impl actix::Handler<WsMessage> for Dummy {
            type Result = ();
            fn handle(&mut self, _: WsMessage, _: &mut actix::Context<Self>) {}
        }

        let pool = deadpool_redis::Config::from_url("redis://127.0.0.1:6379")
            .create_pool(Some(deadpool_redis::Runtime::Tokio1))
            .unwrap();
        let state = WsRedisState::with_default_limits(pool);
        let conn_id = "test-conn-1".to_string();
        let profile_id = Uuid::new_v4();

        let addr: actix::Addr<Dummy> = Dummy.start();
        let recipient = addr.recipient();

        state
            .register_local(&conn_id, recipient, profile_id, Some("room1".into()))
            .await;

        {
            let map = state.local_connections.lock().await;
            assert!(map.contains_key(&conn_id));
            assert_eq!(map[&conn_id].profile_id, profile_id);
        }

        state.unregister_local(&conn_id).await;

        {
            let map = state.local_connections.lock().await;
            assert!(!map.contains_key(&conn_id));
        }
    }

    fn state_with_envelope_secret(secret: &str) -> WsRedisState {
        let pool = deadpool_redis::Config::from_url("redis://127.0.0.1:6379")
            .create_pool(Some(deadpool_redis::Runtime::Tokio1))
            .unwrap();
        WsRedisState::with_default_limits(pool).with_envelope_secret(secret.to_string())
    }

    #[test]
    fn signed_envelope_round_trips_and_forgeries_are_dropped() {
        let state = state_with_envelope_secret("envelope-secret-a");
        let inner = serde_json::json!({
            "type": "broadcast",
            "payload": WsMessage::chat("hello", "alice"),
        })
        .to_string();

        let signed = state.sign_envelope(&inner);
        assert_eq!(state.verify_and_unwrap(&signed), Some(inner.clone()));

        let tampered = signed.replace("hello", "forged!");
        assert_eq!(state.verify_and_unwrap(&tampered), None);

        // Anything that never went through a signing publisher is forged
        // as far as a secret-configured instance is concerned.
        assert_eq!(state.verify_and_unwrap(&inner), None);

        let other_instance = state_with_envelope_secret("envelope-secret-b");
        assert_eq!(other_instance.verify_and_unwrap(&signed), None);

        // Without a secret the wire format stays the legacy bare envelope.
        let unsigned_pool = deadpool_redis::Config::from_url("redis://127.0.0.1:6379")
            .create_pool(Some(deadpool_redis::Runtime::Tokio1))
            .unwrap();
        let unsigned = WsRedisState::with_default_limits(unsigned_pool);
        assert_eq!(unsigned.sign_envelope(&inner), inner);
        assert_eq!(unsigned.verify_and_unwrap(&inner), Some(inner));
    }

    #[actix_web::test]
    async fn handle_pubsub_message_drops_a_forged_broadcast() {
        use std::sync::{Arc as StdArc, Mutex as StdMutex};

        struct Recorder {
            received: StdArc<StdMutex<Vec<String>>>,
        }

        impl actix::Actor for Recorder {
            type Context = actix::Context<Self>;
        }

        impl actix::Handler<WsMessage> for Recorder {
            type Result = ();
            fn handle(&mut self, msg: WsMessage, _: &mut actix::Context<Self>) {
                self.received
                    .lock()
                    .expect("recorder lock")
                    .push(serde_json::to_string(&msg).expect("message serializes"));
            }
        }

        let received = StdArc::new(StdMutex::new(Vec::new()));
        let recorder = Recorder {
            received: received.clone(),
        };
        let addr = recorder.start();

        let state = state_with_envelope_secret("envelope-secret-a");
        state
            .register_local("conn-forged", addr.recipient(), Uuid::new_v4(), None)
            .await;

        let inner = serde_json::json!({
            "type": "broadcast",
            "payload": WsMessage::chat("forged hello", "mallory"),
        })
        .to_string();

        state
            .handle_pubsub_message(&inner)
            .await
            .expect("a forged envelope is dropped, not an error");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            received.lock().expect("recorder lock").is_empty(),
            "an unsigned broadcast never reaches a local socket"
        );

        let signed = state.sign_envelope(&inner);
        state
            .handle_pubsub_message(&signed)
            .await
            .expect("a signed envelope is handled");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let delivered = received.lock().expect("recorder lock");
        assert_eq!(delivered.len(), 1, "a signed broadcast is delivered");
        assert!(delivered[0].contains("forged hello"));
    }
}
