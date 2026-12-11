#![allow(dead_code)]

use std::sync::Arc;

use actix::prelude::*;
use actix_web::{HttpRequest, HttpResponse, web};
use actix_web_actors::ws;
use diesel_async::RunQueryDsl;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::errors::{AppError, AppResult};
use crate::middleware::token_revocation::{
    RevocationAnswers, RevocationOutcome, decide_revocation_with_credential_version,
};
use crate::repositories::access_token_blacklist::{AccessTokenBlacklist, hash_token_for_blacklist};
use crate::ws::redis_state::WsRedisState;
use crate::ws::server::{ConnectionInfo, WsMessage};

/// The client IP for connection limiting and registration: behind a
/// trusted proxy this is the forwarded client address, otherwise the
/// peer. (Behind nginx every socket otherwise shares the proxy's IP
/// bucket, defeating the per-IP limit.)
fn resolved_ws_client_ip(req: &HttpRequest, trusted_proxies: &[ipnet::IpNet]) -> String {
    crate::utils::ip::extract_client_ip(req, trusted_proxies)
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Whether an established socket must be closed now: its token reached
/// `exp`, or the revocation rule no longer reads Valid (revoked, or the
/// store cannot answer and the socket fails closed like the HTTP path).
fn socket_must_close(now_unix: i64, expires_at: i64, outcome: RevocationOutcome) -> bool {
    now_unix >= expires_at || outcome != RevocationOutcome::Valid
}

/// Minimum gap between two chat broadcasts from one socket: an established
/// socket must not fan out unbounded messages to the room.
const CHAT_BROADCAST_MIN_INTERVAL: Duration = Duration::milliseconds(250);

/// Minimum gap between two typing broadcasts from one socket. Typing
/// indicators are emitted per keystroke burst, so they need a tighter
/// budget than chat, but not an unbounded one.
const TYPING_BROADCAST_MIN_INTERVAL: Duration = Duration::milliseconds(500);

/// Whether a broadcast may proceed given the last one from this socket.
fn broadcast_allowed(
    last_broadcast_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
    min_interval: Duration,
) -> bool {
    last_broadcast_at.is_none_or(|last| now - last >= min_interval)
}

const WS_PROTOCOL: &str = "boilerplate-ws";
const WS_AUTH_PROTOCOL_PREFIX: &str = "auth.";

/// WebSocket actor for handling connections with Redis-backed state.
///
/// The actor keeps the handshake token's identity and expiry so the
/// heartbeat can re-run the revocation rule: a socket whose token expires
/// or is revoked (logout, password/2FA change, role assignment) is closed
/// instead of living until the client goes away.
pub struct WebSocketActor {
    pub conn_id: String,
    pub profile_id: Uuid,
    pub user_id: Uuid,
    pub username: String,
    pub room: Option<String>,
    pub ws_state: web::Data<WsRedisState>,
    pub ip: String,
    pub last_pong: OffsetDateTime,
    pub token_expires_at: i64,
    pub token_issued_at: usize,
    pub token_credential_version: Option<u64>,
    pub token_hash: String,
    pub blacklist: Arc<AccessTokenBlacklist>,
    last_chat_broadcast_at: Option<OffsetDateTime>,
    last_typing_broadcast_at: Option<OffsetDateTime>,
}

impl Actor for WebSocketActor {
    type Context = ws::WebsocketContext<Self>;

    fn started(&mut self, ctx: &mut Self::Context) {
        let conn_info = ConnectionInfo {
            profile_id: self.profile_id,
            username: self.username.clone(),
            room: self.room.clone(),
            addr: ctx.address().recipient(),
            ip: self.ip.clone(),
        };
        let ws_state = self.ws_state.clone();
        let conn_id = self.conn_id.clone();
        let addr = ctx.address().recipient();
        let fut = async move {
            let _ = ws_state.add_connection(conn_id, conn_info, addr).await;
        };
        ctx.spawn(actix::fut::wrap_future(fut));

        // Start heartbeat
        let interval = self.ws_state.limits.heartbeat_interval_secs;
        ctx.run_interval(std::time::Duration::from_secs(interval), |act, ctx| {
            let timeout = act.ws_state.limits.client_timeout_secs;
            let elapsed = (OffsetDateTime::now_utc() - act.last_pong).whole_seconds() as u64;

            if elapsed > timeout {
                tracing::warn!(
                    connection_id = %act.conn_id,
                    "WebSocket heartbeat timeout (no pong for {}s)",
                    elapsed
                );
                ctx.close(None);
                ctx.stop();
                return;
            }

            if socket_must_close(
                OffsetDateTime::now_utc().unix_timestamp(),
                act.token_expires_at,
                RevocationOutcome::Valid,
            ) {
                tracing::info!(
                    connection_id = %act.conn_id,
                    "WebSocket token expired; closing socket"
                );
                ctx.close(None);
                ctx.stop();
                return;
            }

            // Re-run the shared revocation rule so logout, credential
            // changes and role assignments close established sockets too.
            let blacklist = act.blacklist.clone();
            let user_id = act.user_id;
            let issued_at = act.token_issued_at;
            let credential_version = act.token_credential_version;
            let token_hash = act.token_hash.clone();
            let fut = async move {
                let blacklisted = blacklist.is_blacklisted(&token_hash).await;
                let epoch = blacklist.credential_epoch(&user_id).await;
                let credential_version_answer = blacklist.credential_version(&user_id).await;
                decide_revocation_with_credential_version(
                    &RevocationAnswers { blacklisted, epoch },
                    issued_at,
                    credential_version,
                    credential_version_answer,
                )
            };
            ctx.spawn(
                actix::fut::wrap_future::<_, Self>(fut).map(|outcome, act, ctx| {
                    if socket_must_close(
                        OffsetDateTime::now_utc().unix_timestamp(),
                        act.token_expires_at,
                        outcome,
                    ) {
                        tracing::info!(
                            connection_id = %act.conn_id,
                            outcome = ?outcome,
                            "WebSocket token no longer valid; closing socket"
                        );
                        ctx.close(None);
                        ctx.stop();
                    }
                }),
            );

            ctx.ping(b"");
        });

        tracing::info!(
            "WebSocket connected: {} (profile: {})",
            self.conn_id,
            self.profile_id
        );
    }

    fn stopped(&mut self, _ctx: &mut Self::Context) {
        let ws_state = self.ws_state.clone();
        let conn_id = self.conn_id.clone();
        let fut = async move {
            let _ = ws_state.remove_connection(&conn_id).await;
        };
        actix::spawn(fut);
        tracing::info!("WebSocket disconnected: {}", self.conn_id);
    }
}

/// Handle messages from other actors (e.g., Pub/Sub delivery)
impl Handler<WsMessage> for WebSocketActor {
    type Result = ();

    fn handle(&mut self, msg: WsMessage, ctx: &mut Self::Context) {
        let text = serde_json::to_string(&msg).unwrap_or_default();
        ctx.text(text);
    }
}

/// Handle WebSocket messages
impl StreamHandler<Result<ws::Message, ws::ProtocolError>> for WebSocketActor {
    fn handle(&mut self, msg: Result<ws::Message, ws::ProtocolError>, ctx: &mut Self::Context) {
        match msg {
            Ok(ws::Message::Ping(msg)) => ctx.pong(&msg),
            Ok(ws::Message::Pong(_)) => {
                self.last_pong = OffsetDateTime::now_utc();
            },
            Ok(ws::Message::Text(text)) => self.handle_message(&text, ctx),
            Ok(ws::Message::Binary(_)) => {},
            Ok(ws::Message::Close(reason)) => {
                ctx.close(reason);
                ctx.stop();
            },
            _ => {},
        }
    }
}

impl WebSocketActor {
    fn handle_message(&mut self, text: &str, ctx: &mut ws::WebsocketContext<Self>) {
        use crate::ws::validation::validate_client_message;

        let action = match validate_client_message(text) {
            Ok(a) => a,
            Err(err) => {
                tracing::warn!(
                    connection_id = %self.conn_id,
                    error_code = %err.error.code,
                    "Invalid WebSocket message"
                );
                ctx.text(err.to_json());
                return;
            },
        };

        match action {
            crate::ws::validation::WsClientAction::JoinRoom { room } => {
                // The broadcast reaches every member of a room, so the room
                // is an access-controlled resource: a subject joins the room
                // that names it or a public project room, never the room of
                // another subject.
                if !crate::ws::validation::room_is_joinable(&room, &self.profile_id) {
                    let refusal = crate::ws::validation::WsValidationError::new(
                        "ROOM_FORBIDDEN",
                        t!("ws.room_forbidden").into_owned(),
                    );
                    ctx.text(refusal.to_json());
                    return;
                }

                self.room = Some(room.clone());
                let conn_info = ConnectionInfo {
                    profile_id: self.profile_id,
                    username: self.username.clone(),
                    room: self.room.clone(),
                    addr: ctx.address().recipient(),
                    ip: self.ip.clone(),
                };
                let ws_state = self.ws_state.clone();
                let conn_id = self.conn_id.clone();
                let addr = ctx.address().recipient();
                ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                    let _ = ws_state.add_connection(conn_id, conn_info, addr).await;
                }));

                // Update local room tracking
                let ws_state = self.ws_state.clone();
                let conn_id = self.conn_id.clone();
                let room_clone = self.room.clone();
                ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                    ws_state.update_local_room(&conn_id, room_clone).await;
                }));

                let response = WsMessage::new(
                    "joined_room",
                    serde_json::json!({
                        "room": room,
                        "user": self.username,
                    }),
                );
                ctx.text(serde_json::to_string(&response).unwrap_or_default());
            },
            crate::ws::validation::WsClientAction::LeaveRoom => {
                self.room = None;
                let ws_state = self.ws_state.clone();
                let conn_id = self.conn_id.clone();
                ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                    ws_state.update_local_room(&conn_id, None).await;
                }));
            },
            crate::ws::validation::WsClientAction::Chat { content } => {
                if let Some(room) = &self.room {
                    let now = OffsetDateTime::now_utc();
                    if !broadcast_allowed(
                        self.last_chat_broadcast_at,
                        now,
                        CHAT_BROADCAST_MIN_INTERVAL,
                    ) {
                        tracing::debug!(
                            connection_id = %self.conn_id,
                            "chat broadcast rate limited: message dropped"
                        );
                        return;
                    }
                    self.last_chat_broadcast_at = Some(now);
                    let chat_msg = WsMessage::chat(&content, &self.username);
                    let ws_state = self.ws_state.clone();
                    let room = room.to_string();
                    ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                        let _ = ws_state.broadcast_to_room(&room, &chat_msg).await;
                    }));
                }
            },
            crate::ws::validation::WsClientAction::Typing => {
                if let Some(room) = &self.room {
                    let now = OffsetDateTime::now_utc();
                    if !broadcast_allowed(
                        self.last_typing_broadcast_at,
                        now,
                        TYPING_BROADCAST_MIN_INTERVAL,
                    ) {
                        tracing::debug!(
                            connection_id = %self.conn_id,
                            "typing broadcast rate limited: message dropped"
                        );
                        return;
                    }
                    self.last_typing_broadcast_at = Some(now);
                    let typing_msg = WsMessage::new(
                        "typing",
                        serde_json::json!({
                            "user": self.username,
                            "room": room,
                        }),
                    );
                    let ws_state = self.ws_state.clone();
                    let room = room.clone();
                    let profile_id = self.profile_id;
                    ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                        let _ = ws_state
                            .broadcast_to_room_except(&room, profile_id, &typing_msg)
                            .await;
                    }));
                }
            },
            crate::ws::validation::WsClientAction::StopTyping => {
                if let Some(room) = &self.room {
                    let stop_typing_msg = WsMessage::new(
                        "stop_typing",
                        serde_json::json!({
                            "user": self.username,
                            "room": room,
                        }),
                    );
                    let ws_state = self.ws_state.clone();
                    let room = room.clone();
                    let profile_id = self.profile_id;
                    ctx.spawn(actix::fut::wrap_future::<_, Self>(async move {
                        let _ = ws_state
                            .broadcast_to_room_except(&room, profile_id, &stop_typing_msg)
                            .await;
                    }));
                }
            },
            crate::ws::validation::WsClientAction::Ping => {
                let pong = WsMessage::new(
                    "pong",
                    serde_json::json!({
                        "timestamp": OffsetDateTime::now_utc().unix_timestamp(),
                    }),
                );
                ctx.text(serde_json::to_string(&pong).unwrap_or_default());
            },
        }
    }
}

/// WebSocket upgrade handler with Redis-backed state
pub async fn ws_handler(
    req: HttpRequest,
    stream: web::Payload,
    ws_state: web::Data<crate::ws::redis_state::WsRedisState>,
) -> AppResult<HttpResponse> {
    let conn_id = Uuid::new_v4().to_string();

    let token = crate::ws::server::extract_ws_protocol_token(&req);

    /// The verified socket session the actor keeps for revalidation.
    struct WsSession {
        profile_id: Uuid,
        user_id: Uuid,
        issued_at: usize,
        credential_version: Option<u64>,
        expires_at: i64,
        token_hash: String,
        blacklist: Arc<AccessTokenBlacklist>,
    }

    let session = match token {
        Some(t) => {
            let state = req.app_data::<web::Data<AppState>>();
            let secrets = state
                .as_ref()
                .map(|s| s.config.jwt_secrets.clone())
                .unwrap_or_default();

            match crate::middleware::auth::verify_token_with_secrets(
                &t,
                &secrets,
                crate::middleware::auth::WEBSOCKET_TOKEN_USE,
                &state
                    .as_ref()
                    .map(|s| s.config.jwt_audience.clone())
                    .unwrap_or_else(|| crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string()),
            ) {
                Ok(result) => {
                    if let Some(m) = state.as_ref().map(|s| s.metrics.clone()) {
                        match result.outcome {
                            crate::middleware::auth::JwtVerifyOutcome::DirectMatch => {
                                m.record_jwt_direct_match()
                            },
                            crate::middleware::auth::JwtVerifyOutcome::FallbackMatch => {
                                m.record_jwt_fallback_match()
                            },
                            crate::middleware::auth::JwtVerifyOutcome::Rejected => {
                                m.record_jwt_rejected()
                            },
                        }
                    }

                    // A valid signature is not a live session: the handshake
                    // runs the same revocation rule the HTTP path enforces,
                    // credential version included, so a token revoked by
                    // logout, or one predating a password change,
                    // cannot keep a socket open until it expires.
                    let Some(app_state) = state.as_ref() else {
                        return Err(AppError::ServiceUnavailable(
                            t!("middleware.token_status_unavailable").into_owned(),
                        ));
                    };
                    let blacklist = Arc::new(AccessTokenBlacklist::new(app_state.redis.clone()));
                    let token_hash = hash_token_for_blacklist(&t);
                    let answers = RevocationAnswers {
                        blacklisted: blacklist.is_blacklisted(&token_hash).await,
                        epoch: blacklist.credential_epoch(&result.claims.sub).await,
                    };
                    let credential_version_answer =
                        blacklist.credential_version(&result.claims.sub).await;

                    match decide_revocation_with_credential_version(
                        &answers,
                        result.claims.iat,
                        result.claims.credential_version,
                        credential_version_answer,
                    ) {
                        RevocationOutcome::Valid => {
                            // A locked or unconfirmed account holds no live
                            // socket either (same rule as /me and /profile).
                            #[derive(diesel::QueryableByName)]
                            struct AccountStateRow {
                                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>)]
                                locked_at: Option<OffsetDateTime>,
                                #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Timestamptz>)]
                                confirmed_at: Option<OffsetDateTime>,
                            }

                            let unavailable = || {
                                AppError::ServiceUnavailable(
                                    t!("middleware.token_status_unavailable").into_owned(),
                                )
                            };
                            let mut conn = app_state.db.get().await.map_err(|error| {
                                tracing::error!(
                                    event = "auth.ws_account_state_unavailable",
                                    error = %error,
                                    "WebSocket account-state lookup unavailable; failing closed"
                                );
                                unavailable()
                            })?;
                            let account: Option<AccountStateRow> = match diesel::sql_query(
                                "SELECT locked_at, confirmed_at FROM users WHERE id = $1",
                            )
                            .bind::<diesel::sql_types::Uuid, _>(result.claims.sub)
                            .get_result(&mut conn)
                            .await
                            {
                                Ok(row) => Some(row),
                                Err(diesel::result::Error::NotFound) => None,
                                Err(error) => {
                                    tracing::error!(
                                        event = "auth.ws_account_state_unavailable",
                                        error = %error,
                                        "WebSocket account-state lookup unavailable; failing closed"
                                    );
                                    return Err(unavailable());
                                },
                            };
                            let lockout_cutoff = OffsetDateTime::now_utc()
                                - time::Duration::seconds(
                                    app_state.config.account_lockout_duration_secs,
                                );
                            let blocked = match &account {
                                None => true,
                                Some(row) => {
                                    row.confirmed_at.is_none()
                                        || row
                                            .locked_at
                                            .is_some_and(|locked_at| locked_at > lockout_cutoff)
                                },
                            };
                            if blocked {
                                return Err(AppError::Unauthorized(
                                    t!("middleware.token_revoked").into_owned(),
                                ));
                            }

                            WsSession {
                                profile_id: result.claims.profile_id,
                                user_id: result.claims.sub,
                                issued_at: result.claims.iat,
                                credential_version: result.claims.credential_version,
                                expires_at: result.claims.exp as i64,
                                token_hash,
                                blacklist,
                            }
                        },
                        RevocationOutcome::Revoked => {
                            tracing::info!(
                                event = "auth.ws_token_revoked",
                                user_id = %result.claims.sub,
                                "WebSocket token revoked; refusing the handshake"
                            );
                            return Err(AppError::Unauthorized(
                                t!("middleware.token_revoked").into_owned(),
                            ));
                        },
                        RevocationOutcome::Indeterminate => {
                            if let Some((event, error)) = answers.indeterminacy_cause() {
                                tracing::error!(
                                    event,
                                    error = %error,
                                    "WebSocket revocation status unavailable (Redis); failing closed"
                                );
                            }
                            return Err(AppError::ServiceUnavailable(
                                t!("middleware.token_status_unavailable").into_owned(),
                            ));
                        },
                    }
                },
                Err(_) => {
                    tracing::warn!("WebSocket auth failed");
                    return Err(AppError::Unauthorized(
                        t!("middleware.invalid_token").into_owned(),
                    ));
                },
            }
        },
        None => {
            return Err(AppError::Unauthorized(
                t!("auth.missing_token").into_owned(),
            ));
        },
    };

    let profile_id = session.profile_id;

    let ip = resolved_ws_client_ip(&req, ws_state.trusted_proxies());

    if let Err(e) = ws_state.check_connection_limits(&ip).await {
        tracing::warn!(
            connection_id = %conn_id,
            ip = %ip,
            error = %e,
            "WebSocket connection rejected"
        );
        return Err(e);
    }

    tracing::info!(
        "WebSocket connection: {} (profile: {}, ip: {})",
        conn_id,
        profile_id,
        ip
    );

    let ws_actor = WebSocketActor {
        conn_id,
        profile_id,
        user_id: session.user_id,
        username: profile_id.to_string(),
        room: None,
        ws_state,
        ip,
        last_pong: OffsetDateTime::now_utc(),
        token_expires_at: session.expires_at,
        token_issued_at: session.issued_at,
        token_credential_version: session.credential_version,
        token_hash: session.token_hash,
        blacklist: session.blacklist,
        last_chat_broadcast_at: None,
        last_typing_broadcast_at: None,
    };

    ws::WsResponseBuilder::new(ws_actor, &req, stream)
        .protocols(&[WS_PROTOCOL])
        .start()
        .map_err(|e| AppError::Internal(format!("WebSocket error: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_token_closes_even_when_revocation_reads_valid() {
        assert!(socket_must_close(100, 100, RevocationOutcome::Valid));
        assert!(socket_must_close(101, 100, RevocationOutcome::Valid));
    }

    #[test]
    fn a_revoked_or_indeterminate_token_closes_before_expiry() {
        assert!(socket_must_close(50, 100, RevocationOutcome::Revoked));
        assert!(socket_must_close(50, 100, RevocationOutcome::Indeterminate));
    }

    #[test]
    fn a_live_token_stays_open() {
        assert!(!socket_must_close(50, 100, RevocationOutcome::Valid));
    }

    #[test]
    fn ws_client_ip_comes_from_forwarded_headers_behind_a_trusted_proxy() {
        let trusted: Vec<ipnet::IpNet> = vec!["127.0.0.0/8".parse().expect("proxy net")];
        let req = actix_web::test::TestRequest::get()
            .peer_addr("127.0.0.1:4321".parse().expect("peer addr"))
            .insert_header(("x-forwarded-for", "203.0.113.5"))
            .to_http_request();

        assert_eq!(resolved_ws_client_ip(&req, &trusted), "203.0.113.5");
        assert_eq!(
            resolved_ws_client_ip(&req, &[]),
            "127.0.0.1",
            "without a trusted proxy the forwarded chain is ignored"
        );
    }

    #[test]
    fn first_broadcast_is_always_allowed() {
        let now = OffsetDateTime::from_unix_timestamp(1_000).expect("valid timestamp");
        assert!(broadcast_allowed(None, now, CHAT_BROADCAST_MIN_INTERVAL));
    }

    #[test]
    fn broadcasts_inside_the_interval_are_refused_and_after_it_allowed() {
        let sent_at = OffsetDateTime::from_unix_timestamp(1_000).expect("valid timestamp");
        assert!(!broadcast_allowed(
            Some(sent_at),
            sent_at + Duration::milliseconds(100),
            CHAT_BROADCAST_MIN_INTERVAL,
        ));
        assert!(broadcast_allowed(
            Some(sent_at),
            sent_at + CHAT_BROADCAST_MIN_INTERVAL,
            CHAT_BROADCAST_MIN_INTERVAL,
        ));
    }
}
