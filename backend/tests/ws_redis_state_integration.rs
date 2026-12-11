//! Integration tests for Redis-backed WebSocket connection registration.
//!
//! The contract under test is idempotency per connection id: the actor
//! registers on connect and again on every `join_room`, and the global,
//! per-IP and presence counters must move exactly once per connection.
//!
//! Prerequisites:
//! - Redis running at REDIS_URL_TEST (default: redis://127.0.0.1:6379)

use actix::{Actor, Addr, Context, Handler};
use uuid::Uuid;

use backend::ws::redis_state::WsRedisState;
use backend::ws::server::{ConnectionInfo, WsMessage};

struct Dummy;

impl Actor for Dummy {
    type Context = Context<Self>;
}

impl Handler<WsMessage> for Dummy {
    type Result = ();

    fn handle(&mut self, _msg: WsMessage, _ctx: &mut Context<Self>) {}
}

fn redis_pool() -> deadpool_redis::Pool {
    let redis_url =
        std::env::var("REDIS_URL_TEST").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let mut cfg = deadpool_redis::Config::from_url(&redis_url);
    cfg.pool = Some(deadpool_redis::PoolConfig::new(5));
    cfg.create_pool(Some(deadpool_redis::Runtime::Tokio1))
        .expect("Failed to create Redis pool")
}

#[actix_web::test]
async fn repeated_registration_counts_the_connection_once() {
    let state = WsRedisState::with_default_limits(redis_pool());
    let profile_id = Uuid::new_v4();
    let ip = format!("test-{}", Uuid::new_v4());
    let conn_id = format!("conn-{}", Uuid::new_v4());
    let addr: Addr<Dummy> = Dummy.start();

    fn info(addr: &Addr<Dummy>, profile_id: Uuid, ip: &str, room: &str) -> ConnectionInfo {
        ConnectionInfo {
            profile_id,
            username: "test_user".to_string(),
            room: Some(room.to_string()),
            addr: addr.clone().recipient(),
            ip: ip.to_string(),
        }
    }

    let total_before = state
        .total_connections()
        .await
        .expect("global counter read");

    assert!(
        state
            .add_connection(
                conn_id.clone(),
                info(&addr, profile_id, &ip, "room-a"),
                addr.clone().recipient(),
            )
            .await
            .expect("first registration"),
        "the first registration is the online transition"
    );

    // The join_room path registers the same connection again, now naming
    // another room: counters and presence must not move a second time.
    assert!(
        !state
            .add_connection(
                conn_id.clone(),
                info(&addr, profile_id, &ip, "room-b"),
                addr.clone().recipient(),
            )
            .await
            .expect("second registration"),
        "a repeat registration is not a new online transition"
    );
    assert_eq!(
        state
            .total_connections()
            .await
            .expect("global counter read"),
        total_before + 1
    );
    assert_eq!(
        state
            .get_presence(profile_id)
            .await
            .expect("presence read")
            .active_connections,
        1
    );

    state
        .remove_connection(&conn_id)
        .await
        .expect("connection removal");
    assert_eq!(
        state
            .total_connections()
            .await
            .expect("global counter read"),
        total_before
    );
    assert_eq!(
        state
            .get_presence(profile_id)
            .await
            .expect("presence read")
            .active_connections,
        0
    );

    // A second removal is a no-op: counters never go negative.
    state
        .remove_connection(&conn_id)
        .await
        .expect("repeated removal");
    assert_eq!(
        state
            .total_connections()
            .await
            .expect("global counter read"),
        total_before
    );
}

#[actix_web::test]
async fn registration_past_the_global_limit_is_refused_atomically() {
    let limits = backend::ws::server::WsLimits {
        max_connections_per_ip: 100,
        heartbeat_interval_secs: 30,
        client_timeout_secs: 60,
        ..Default::default()
    };
    let probe = WsRedisState::new(redis_pool(), limits.clone());
    let total_before = probe
        .total_connections()
        .await
        .expect("global counter read");
    let state = WsRedisState::new(
        redis_pool(),
        backend::ws::server::WsLimits {
            max_global_connections: total_before + 1,
            ..limits
        },
    );

    let addr: Addr<Dummy> = Dummy.start();
    let ip = format!("test-{}", Uuid::new_v4());
    let info = |conn_ip: &str| ConnectionInfo {
        profile_id: Uuid::new_v4(),
        username: "test_user".to_string(),
        room: Some("room-a".to_string()),
        addr: addr.clone().recipient(),
        ip: conn_ip.to_string(),
    };

    let first_conn = format!("conn-{}", Uuid::new_v4());
    assert!(
        state
            .add_connection(first_conn.clone(), info(&ip), addr.clone().recipient())
            .await
            .expect("the registration that fits the limit succeeds"),
        "the fitting registration is the online transition"
    );

    // The next distinct connection would exceed the global cap: refused
    // inside the registration script itself, not by a racy pre-check.
    let second_conn = format!("conn-{}", Uuid::new_v4());
    let refused = state
        .add_connection(second_conn, info(&ip), addr.clone().recipient())
        .await;
    assert!(
        refused.is_err(),
        "registration past the global limit must be refused atomically"
    );
    assert_eq!(
        state
            .total_connections()
            .await
            .expect("global counter read"),
        total_before + 1,
        "a refused registration does not move the counter"
    );

    state
        .remove_connection(&first_conn)
        .await
        .expect("connection removal");
    assert_eq!(
        state
            .total_connections()
            .await
            .expect("global counter read"),
        total_before
    );
}
