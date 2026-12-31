//! API bootstrap: observability, dependency wiring, Actix app assembly and TLS.

use std::sync::Arc;

use actix_web::{
    App, HttpResponse, HttpServer,
    middleware::{NormalizePath, TrailingSlash},
    web,
};
use deadpool_redis::{Config as RedisConfig, Runtime};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::AppState;
use crate::config::AppConfig;
use crate::config::app_config::{
    Environment, REDIS_POOL_MIN_PRODUCTION, REDIS_POOL_RECOMMENDED_PRODUCTION,
};
use crate::db::database::Database;
use crate::errors::AppError;

/// Default 404 handler. Delegates to `AppError::NotFound` so the response
/// shape and i18n (per-request locale via thread-local) stay consistent with
/// every other error response.
async fn not_found() -> Result<HttpResponse, AppError> {
    Err(AppError::not_found())
}

/// Initialize OpenTelemetry tracer provider with configurable sampling.
///
/// Uses `TelemetryConfig` to read `OTEL_SAMPLER`, `OTEL_SAMPLER_RATIO`,
/// `OTEL_EXPORTER_OTLP_ENDPOINT`, and `OTEL_ENABLED` env vars.
/// Returns None if OTEL is disabled or initialization fails.
fn init_opentelemetry(
    environment: &Environment,
) -> Option<opentelemetry_sdk::trace::SdkTracerProvider> {
    use opentelemetry_otlp::WithExportConfig;

    let telemetry = crate::config::telemetry::TelemetryConfig::from_env();

    if !telemetry.enabled {
        tracing::info!("OpenTelemetry disabled via OTEL_ENABLED=false");
        return None;
    }

    let resource = opentelemetry_sdk::Resource::builder()
        .with_attributes(vec![
            opentelemetry::KeyValue::new("service.name", "backend-api"),
            opentelemetry::KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        ])
        .build();

    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(&telemetry.endpoint)
        .build()
    {
        Ok(exporter) => exporter,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to create OTLP span exporter");
            return None;
        },
    };

    let sampler = telemetry.build_sampler();

    // Warn if sampling 100% of traces in production — will overwhelm OTLP endpoint
    if telemetry.is_full_coverage() {
        match environment {
            Environment::Production => {
                tracing::error!(
                    event = "otel.full_coverage_production",
                    sampler = ?telemetry.sampler,
                    "OpenTelemetry is sampling 100% of traces in PRODUCTION. \
                      Refusing to enable tracing to avoid overwhelming the OTLP endpoint. \
                      Set OTEL_SAMPLER=ratio_based and OTEL_SAMPLER_RATIO=0.1 (or similar) \
                      to reduce trace volume."
                );
                return None;
            },
            Environment::Staging => {
                tracing::warn!(
                    event = "otel.full_coverage_staging",
                    sampler = ?telemetry.sampler,
                    "OpenTelemetry is sampling 100% of traces in staging. \
                     Consider OTEL_SAMPLER=ratio_based OTEL_SAMPLER_RATIO=0.5 \
                     to better simulate production conditions."
                );
            },
            Environment::Development | Environment::Test => {},
        }
    }

    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .with_sampler(sampler)
        .build();

    telemetry.log_config();
    Some(provider)
}

/// Initialize the tracing subscriber, optionally with an OpenTelemetry layer.
/// Returns the tracer provider (if any) so it can be shut down before exit.
fn init_telemetry(
    environment: &Environment,
) -> Option<opentelemetry_sdk::trace::SdkTracerProvider> {
    let otel_provider = init_opentelemetry(environment);

    let registry = tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "backend=info,actix_web=info,http.request=info".into()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_thread_ids(true)
                .with_file(true)
                .with_line_number(true)
                .pretty(),
        );

    if let Some(ref provider) = otel_provider {
        use opentelemetry::trace::TracerProvider;
        let tracer = provider.tracer("backend-api");
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        registry.with(otel_layer).init();
    } else {
        registry.init();
    }

    otel_provider
}

/// Load .env from project root, parse and validate the application config.
fn load_config() -> Arc<AppConfig> {
    let env_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("CARGO_MANIFEST_DIR parent")
        .join(".env");
    dotenvy::from_path(env_path).ok();

    let config = AppConfig::from_env().expect("Failed to load configuration");
    config.validate_or_panic();

    Arc::new(config)
}

/// Runtime handles shared with the HTTP application and background tasks.
struct AppRuntime {
    state: web::Data<AppState>,
    container: web::Data<crate::repositories::AppContainer>,
    ws_state: web::Data<crate::ws::WsRedisState>,
}

/// Build the Redis connection pool from config, logging sizing guidance for
/// production workloads.
fn build_redis_pool(config: &AppConfig) -> deadpool_redis::Pool {
    let mut redis_cfg = RedisConfig::from_url(&config.redis_url);
    redis_cfg.pool = Some(deadpool_redis::PoolConfig::new(config.redis_pool_size));

    // Log Redis pool configuration for debugging
    tracing::info!(
        event = "redis.pool_config",
        pool_size = config.redis_pool_size,
        "Redis connection pool configured"
    );

    let is_production = matches!(config.environment, Environment::Production);

    // Warn if pool size is too low for production workloads
    if is_production && config.redis_pool_size < REDIS_POOL_MIN_PRODUCTION {
        tracing::error!(
            event = "redis.pool_size_below_minimum",
            pool_size = config.redis_pool_size,
            recommended = REDIS_POOL_MIN_PRODUCTION,
            "Redis pool size is below the production minimum. \
             Consider increasing REDIS_POOL_SIZE to {}+ for high-concurrency workloads \
             (rate limiting, caching, session storage, token blacklisting).",
            REDIS_POOL_MIN_PRODUCTION
        );
    } else if is_production && config.redis_pool_size < REDIS_POOL_RECOMMENDED_PRODUCTION {
        tracing::warn!(
            event = "redis.pool_size_below_recommended",
            pool_size = config.redis_pool_size,
            recommended = REDIS_POOL_RECOMMENDED_PRODUCTION,
            "Redis pool size is below the recommended production value of {}. \
             Current size ({}) may be insufficient for high-concurrency workloads \
             (rate limiting, caching, session storage, token blacklisting, WebSocket Pub/Sub). \
             Consider setting REDIS_POOL_SIZE={} or higher.",
            REDIS_POOL_RECOMMENDED_PRODUCTION,
            config.redis_pool_size,
            REDIS_POOL_RECOMMENDED_PRODUCTION
        );
    }

    redis_cfg
        .create_pool(Some(Runtime::Tokio1))
        .expect("Failed to create Redis connection pool")
}

/// Build the DB/Redis pools, WebSocket state, and the AppState.
async fn build_runtime(
    config: &Arc<AppConfig>,
    boot_start: std::time::Instant,
    otel_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
) -> AppRuntime {
    let api_db = Database::from_config(config);
    let db_pool = api_db.pool.clone();
    let db_pool_for_container = db_pool.clone();

    let redis_pool = build_redis_pool(config);
    let redis_pool_for_container = redis_pool.clone();

    // Best-effort reachability check at boot: Redis is required for rate
    // limiting, caching and pub/sub. A failure here (e.g. REDIS_URL
    // pointing at an unresolvable host outside docker) makes the API
    // return 503 on every request, so warn loudly and early.
    let redis_pool_for_check = redis_pool.clone();
    actix::spawn(async move {
        match redis_pool_for_check.get().await {
            Ok(mut conn) => {
                if let Err(e) = redis::AsyncCommands::ping::<String>(&mut conn).await {
                    tracing::warn!(
                        event = "redis.unreachable_at_boot",
                        error = %e,
                        "Redis is unreachable at boot. Set REDIS_URL to a reachable host \
                         (e.g. redis://:password@localhost:6379 in dev) or start the \
                         redis service. Rate limiting will fail closed (503) until \
                         Redis recovers."
                    );
                }
            },
            Err(e) => {
                tracing::warn!(
                    event = "redis.unreachable_at_boot",
                    error = %e,
                    "Redis pool could not hand out a connection at boot. \
                     Set REDIS_URL to a reachable host (e.g. \
                     redis://:password@localhost:6379 in dev) or start the \
                     redis service."
                );
            },
        }
    });

    // Single shared WebSocket state: the connection handler (served via
    // `web::Data`) and the Pub/Sub listener (served via `AppState.ws`) MUST
    // observe the same `local_connections` map, otherwise cross-worker
    // broadcasts are never delivered to local sockets.
    let mut ws_state =
        crate::ws::WsRedisState::new(redis_pool.clone(), crate::ws::WsLimits::default())
            .with_trusted_proxies(config.trusted_proxies.clone());
    // Every instance already shares the JWT signing secrets to accept
    // each other's tokens; the first active secret doubles as the Pub/Sub
    // envelope key (domain-separated by the `ws-pubsub-v1:` MAC prefix),
    // so forged envelopes are dropped instead of delivered.
    if let Some(signing) = config.jwt_secrets.first() {
        ws_state = ws_state.with_envelope_secret(signing.secret.clone());
    }

    let metrics = Arc::new(crate::services::metrics_service::MetricsRegistry::new());
    let state = web::Data::new(AppState {
        db: db_pool,
        redis: redis_pool,
        config: config.clone(),
        metrics: metrics.clone(),
        ws: ws_state.clone(),
        // Cache Arc<Vec<JwtSecretKey>> for cheap O(1) clones in JWT middleware.
        // Avoids cloning the full Vec on every authenticated request.
        jwt_secrets: Arc::new(config.jwt_secrets.clone()),
        // OpenTelemetry tracer provider (kept alive for span export)
        otel_provider,
    });

    // Record cold-start duration (time from boot_start to AppState ready)
    state.metrics.record_cold_start(boot_start.elapsed());

    let container = web::Data::new(crate::repositories::AppContainer::new(
        db_pool_for_container,
        redis_pool_for_container,
        (**config).clone(),
    ));

    AppRuntime {
        state,
        container,
        ws_state: web::Data::new(ws_state),
    }
}

/// Spawn the WebSocket Pub/Sub listener and the audit log chain verifier.
fn start_background_tasks(
    state: &web::Data<AppState>,
    container: &web::Data<crate::repositories::AppContainer>,
) {
    // Start WebSocket Pub/Sub listener for distributed message delivery.
    // Uses the configured Redis URL (not a separate env lookup) and backs off
    // exponentially so a missing Redis does not spam the log forever.
    let pubsub_state = std::sync::Arc::new(state.ws.clone());
    let pubsub_redis_url = state.config.redis_url.clone();
    actix::spawn(async move {
        let mut backoff = std::time::Duration::from_secs(5);
        loop {
            match crate::ws::redis_state::run_pubsub_listener(
                pubsub_state.clone(),
                &pubsub_redis_url,
            )
            .await
            {
                Ok(()) => {
                    tracing::warn!("WebSocket Pub/Sub listener exited; restarting");
                },
                Err(e) => {
                    tracing::error!(
                        "WebSocket Pub/Sub listener failed: {}; retrying in {:?}",
                        e,
                        backoff
                    );
                },
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(std::time::Duration::from_secs(60));
        }
    });

    // Start the rejection share watchdog: samples the metrics registry off the
    // request path and warns once per crossing event (see services::alert_watchdog).
    let alert_config = crate::services::alert_watchdog::Alert429Config {
        enabled: state.config.alert_429_enabled,
        threshold_share: state.config.alert_429_threshold_share,
        window_secs: state.config.alert_429_window_secs,
    };
    let alert_registry = state.metrics.clone();
    actix::spawn(async move {
        crate::services::alert_watchdog::run_429_share_watchdog(alert_registry, alert_config).await;
    });

    // Start background audit log chain verifier (hourly by default)
    let audit_repo_for_verifier = container.domain_audit_logs.clone();
    let audit_anchor_secret = container
        .config
        .jwt_secrets
        .first()
        .map(|signing| signing.secret.clone());
    actix::spawn(async move {
        crate::services::audit_log_verifier::run_audit_log_verifier(
            audit_repo_for_verifier,
            audit_anchor_secret,
        )
        .await;
    });
}

pub async fn run() -> std::io::Result<()> {
    let boot_start = std::time::Instant::now();

    rust_i18n::set_locale("pt-BR");

    let config = load_config();
    let otel_provider = init_telemetry(&config.environment);

    tracing::info!(
        event = "server.starting",
        version = env!("CARGO_PKG_VERSION"),
        host = %config.host,
        port = config.port,
        "Starting Backend API"
    );

    let runtime = build_runtime(&config, boot_start, otel_provider).await;
    start_background_tasks(&runtime.state, &runtime.container);

    let cors_origins = crate::middleware::cors::parse_cors_origins(&config);
    let json_limit = config.json_payload_limit;
    let form_limit = config.form_payload_limit;

    // Actix application factory shared by every worker.
    let app = move || {
        let pool_for_router = runtime.state.redis.clone();
        let metrics_for_router = runtime.state.metrics.clone();

        App::new()
            .app_data(runtime.state.clone())
            .app_data(runtime.container.clone())
            .app_data(runtime.ws_state.clone())
            .app_data(web::JsonConfig::default().limit(json_limit).error_handler(
                |_error, _request| {
                    // Use rust_i18n directly for JSON parse errors
                    let message = t!("errors.bad_request_payload").into_owned();
                    AppError::BadRequest(message).into()
                },
            ))
            .app_data(web::PayloadConfig::new(form_limit))
            .wrap(crate::middleware::cors::build_cors(&cors_origins))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(NormalizePath::new(TrailingSlash::MergeOnly))
            .wrap(crate::middleware::security_headers::SecurityHeaders)
            .wrap(crate::middleware::metrics_middleware::MetricsMiddleware)
            .wrap(crate::middleware::request_log_middleware::RequestLogMiddleware)
            // Per-request locale resolution. Must run BEFORE request_log so
            // the resolved locale appears in the structured log fields.
            .wrap(crate::middleware::locale::LocaleMiddleware::new())
            .service(crate::controllers::health_controller::liveness)
            .configure(|cfg| {
                crate::routes::router::config(
                    cfg,
                    pool_for_router.clone(),
                    metrics_for_router.clone(),
                )
            })
            .default_service(web::route().to(not_found))
    };

    let server = HttpServer::new(app);

    let host = config.host.clone();
    // TLS is terminated at the reverse proxy (nginx/traefik); actix serves
    // plain HTTP. `tls_enabled` is retained in the config for documentation
    // only and must stay false in production.
    let _ = config.tls_enabled;
    let port = config.port;
    tracing::info!(
        event = "server.bind",
        host = %host,
        port = port,
        scheme = "http",
        "HTTP server bound"
    );
    let result = server.bind((host, port))?.shutdown_timeout(30).run().await;

    // OpenTelemetry provider shutdown is handled automatically on process exit
    result
}
