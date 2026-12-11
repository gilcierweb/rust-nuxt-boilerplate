use std::rc::Rc;

use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::{Error, ResponseError, web};
use futures::future::{LocalBoxFuture, Ready, ready};

use crate::errors::AppError;
use crate::models::api_key::{ApiKeyScope, api_key_digest};
use crate::repositories::container::AppContainer;
use crate::repositories::traits::api_keys_trait::IApiKeyRepository;
use crate::utils::constant_time::constant_time_eq;

#[derive(Clone)]
pub struct RequireApiKey {
    exempt_paths: Vec<String>,
    /// Scope the non-metrics surfaces behind this instance require
    /// (`Proxy` for the general API, `Docs` for the docs mount).
    /// `/api/v1/metrics` always requires `Metrics` on top of this.
    required_scope: ApiKeyScope,
}

impl Default for RequireApiKey {
    fn default() -> Self {
        Self {
            exempt_paths: Vec::new(),
            required_scope: ApiKeyScope::Proxy,
        }
    }
}

impl RequireApiKey {
    pub fn new(exempt_paths: Vec<&str>) -> Self {
        Self {
            exempt_paths: exempt_paths.into_iter().map(str::to_owned).collect(),
            required_scope: ApiKeyScope::Proxy,
        }
    }

    /// Require a different scope for this instance's surfaces (the docs
    /// mount uses `Docs`).
    pub fn with_required_scope(mut self, required_scope: ApiKeyScope) -> Self {
        self.required_scope = required_scope;
        self
    }
}

impl<S, B> Transform<S, ServiceRequest> for RequireApiKey
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<actix_web::body::EitherBody<B>>;
    type Error = Error;
    type Transform = RequireApiKeyMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(RequireApiKeyMiddleware {
            service: Rc::new(service),
            exempt_paths: self.exempt_paths.clone(),
            required_scope: self.required_scope,
        }))
    }
}

pub struct RequireApiKeyMiddleware<S> {
    service: Rc<S>,
    exempt_paths: Vec<String>,
    required_scope: ApiKeyScope,
}

impl<S, B> Service<ServiceRequest> for RequireApiKeyMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<actix_web::body::EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let service = self.service.clone();
        let exempt_paths = self.exempt_paths.clone();
        let instance_required_scope = self.required_scope;

        Box::pin(async move {
            let path = req.path().to_string();
            let is_exempt = exempt_paths.iter().any(|pattern| {
                if pattern.ends_with('*') {
                    let prefix = &pattern[..pattern.len() - 1];
                    path.starts_with(prefix)
                } else {
                    path == pattern.as_str()
                }
            });

            if is_exempt {
                return service
                    .call(req)
                    .await
                    .map(ServiceResponse::map_into_left_body);
            }

            let expected_keys = req
                .app_data::<web::Data<AppContainer>>()
                .map(|container| container.config.backend_api_keys.clone())
                .unwrap_or_default();

            let provided_key = extract_api_key(&req);

            // The metrics surface is API-key-only with its own scope, on
            // top of whatever this instance otherwise requires.
            let required_scope = if path.starts_with("/api/v1/metrics") {
                ApiKeyScope::Metrics
            } else {
                instance_required_scope
            };

            // Resolve the presented key to a scope: env bootstrap keys are
            // full-scope; database keys carry their own scope, expiry and
            // revocation, so rotation needs no restart.
            let mut authenticated_scope: Option<ApiKeyScope> = None;
            if let Some(provided) = provided_key.as_deref() {
                if expected_keys
                    .iter()
                    .any(|expected| constant_time_eq(expected, provided))
                {
                    // Env bootstrap keys authenticate constantly (the
                    // frontend proxy), so their usage trail is a debug
                    // fingerprint rather than a per-request info line.
                    let digest = api_key_digest(provided);
                    tracing::debug!(
                        event = "api_key.env_authenticated",
                        key_fingerprint = %&digest[..8],
                        path = %path,
                        "env bootstrap api key authenticated"
                    );
                    authenticated_scope = Some(ApiKeyScope::Full);
                } else if let Some(container) = req.app_data::<web::Data<AppContainer>>() {
                    let digest = api_key_digest(provided);
                    match container.api_keys.find_valid_by_digest(&digest).await {
                        Ok(Some(key)) => {
                            tracing::info!(
                                event = "api_key.authenticated",
                                label = %key.label,
                                scope = %key.scope,
                                path = %path,
                                "database api key authenticated"
                            );
                            let stale = key.last_used_at.is_none_or(|used_at| {
                                time::OffsetDateTime::now_utc() - used_at > time::Duration::hours(1)
                            });
                            if stale
                                && let Err(err) = container.api_keys.touch_last_used(&key.id).await
                            {
                                tracing::warn!(
                                    event = "api_key.touch_last_used_failed",
                                    label = %key.label,
                                    error = %err,
                                    "failed to stamp api key last_used_at"
                                );
                            }
                            authenticated_scope = Some(key.scope);
                        },
                        Ok(None) => {},
                        Err(err) => {
                            tracing::warn!(
                                event = "api_key.lookup_failed",
                                error = %err,
                                "database api key lookup failed; treating the key as unknown"
                            );
                        },
                    }
                }
            }

            let authorized = authenticated_scope.is_some_and(|scope| scope.allows(required_scope));
            if !authorized {
                // Fail closed when nothing is configured at all: in
                // production validate_or_panic already blocks startup on
                // empty env keys, and step two would have found a database
                // key if one existed, so this only happens in development,
                // where the 401 tells the operator exactly what is missing
                // instead of a cryptic 500.
                let message = if expected_keys.is_empty() && authenticated_scope.is_none() {
                    tracing::warn!(
                        event = "api_key.no_keys_configured",
                        "BACKEND_API_KEYS is empty and no database key matched. \
                         Set it in .env (or run scripts/generate-secrets.sh) \
                         to enable /api/v1/admin/*."
                    );
                    "BACKEND_API_KEYS is not configured. Set it in .env or run \
                     scripts/generate-secrets.sh."
                        .to_string()
                } else {
                    t!("middleware.unauthorized").into_owned()
                };
                let response = AppError::Unauthorized(message)
                    .error_response()
                    .map_into_right_body();
                return Ok(req.into_response(response));
            }

            service
                .call(req)
                .await
                .map(ServiceResponse::map_into_left_body)
        })
    }
}

fn extract_api_key(req: &ServiceRequest) -> Option<String> {
    req.headers()
        .get("X-API-Key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            req.headers()
                .get(actix_web::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("ApiKey "))
                .map(str::to_owned)
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use actix_web::{App, HttpResponse, test, web};

    use super::RequireApiKey;
    use crate::repositories::mocks::mock_container;

    fn container_with_api_key() -> crate::repositories::container::AppContainer {
        let mut container = mock_container();
        let mut config = (*container.config).clone();
        config.backend_api_keys = vec!["test-api-key".to_string()];
        container.config = Arc::new(config);
        container
    }

    #[actix_web::test]
    async fn rejects_missing_api_key() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container_with_api_key()))
                .service(
                    web::scope("/internal-test")
                        .wrap(RequireApiKey::default())
                        .default_service(web::to(|| async { HttpResponse::Ok().finish() })),
                ),
        )
        .await;

        let req = test::TestRequest::get().uri("/internal-test").to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn rejects_invalid_api_key() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container_with_api_key()))
                .service(
                    web::scope("/internal-test")
                        .wrap(RequireApiKey::default())
                        .default_service(web::to(|| async { HttpResponse::Ok().finish() })),
                ),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/internal-test")
            .insert_header(("X-API-Key", "wrong-key"))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn accepts_valid_api_key() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container_with_api_key()))
                .service(
                    web::scope("/internal-test")
                        .wrap(RequireApiKey::default())
                        .default_service(web::to(|| async { HttpResponse::Ok().finish() })),
                ),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/internal-test")
            .insert_header(("X-API-Key", "test-api-key"))
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn allows_exempt_path_without_api_key() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container_with_api_key()))
                .service(
                    web::scope("")
                        .wrap(RequireApiKey::new(vec!["/webhooks/*"]))
                        .service(
                            web::resource("/webhooks/stripe")
                                .to(|| async { HttpResponse::Ok().finish() }),
                        ),
                ),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/webhooks/stripe")
            .to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
    }

    #[actix_web::test]
    async fn empty_keys_answer_401_not_500() {
        let mut container = mock_container();
        let mut config = (*container.config).clone();
        config.backend_api_keys = vec![];
        container.config = Arc::new(config);

        let app = test::init_service(
            App::new().app_data(web::Data::new(container)).service(
                web::scope("/internal-test")
                    .wrap(RequireApiKey::default())
                    .default_service(web::to(|| async { HttpResponse::Ok().finish() })),
            ),
        )
        .await;

        let req = test::TestRequest::get().uri("/internal-test").to_request();
        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
    }
}
