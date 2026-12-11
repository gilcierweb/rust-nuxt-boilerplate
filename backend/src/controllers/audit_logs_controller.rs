use actix_web::{HttpRequest, HttpResponse, get, post, web};
use serde::Deserialize;
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use crate::authz::ability::{AbilityAction, AbilityResource, CurrentAbility};
use crate::errors::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::models::audit_log::{AuditLog, NewAuditLog};
use crate::repositories::container::AppContainer;
use crate::repositories::traits::audit_logs_trait::AUDIT_LOG_SORT_FIELDS;
use crate::utils::pagination::{PaginatedResponse, PaginationParams};
use crate::utils::sanitize::{sanitize_input, strip_html};
use crate::utils::validation::first_validation_error_message;

/// List audit logs with pagination and optional sorting.
///
/// Requires the `audit_logs:read` authority.
#[utoipa::path(
    get,
    path = "/api/v1/admin/audit-logs",
    tag = "audit_logs",
    params(
        ("page" = Option<i64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<i64>, Query, description = "Items per page (max 100)"),
        ("sort_by" = Option<String>, Query, description = "Field to sort by"),
        ("sort_dir" = Option<String>, Query, description = "Sort direction: `asc` or `desc`")
    ),
    responses(
        (status = 200, description = "Paginated list of audit logs", body = PaginatedResponse<AuditLog>),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Missing `audit_logs:read` authority")
    ),
    security(("bearer_auth" = []))
)]
#[get("/audit-logs")]
pub async fn list_audit_logs(
    ability: CurrentAbility,
    container: web::Data<AppContainer>,
    pagination: web::Query<PaginationParams>,
    search: web::Query<ListSearch>,
) -> AppResult<HttpResponse> {
    ability.authorize(AbilityAction::Read, AbilityResource::AuditLogs)?;
    let params = pagination.into_inner().validated();
    params.validate_sort_field(&AUDIT_LOG_SORT_FIELDS)?;
    let search = search
        .into_inner()
        .q
        .map(|value| sanitize_input(&strip_html(&value)))
        .filter(|value| !value.trim().is_empty());

    let response = container
        .domain_audit_logs
        .list_paginated(&params, search)
        .await
        .map_err(AppError::Database)?;

    Ok(HttpResponse::Ok().json(response))
}

/// The search box of a list, resolved server side.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ListSearch {
    q: Option<String>,
}

/// Fetch a single audit log entry by its UUID.
///
/// Requires the `audit_logs:read` authority.
#[utoipa::path(
    get,
    path = "/api/v1/admin/audit-logs/{id}",
    tag = "audit_logs",
    params(
        ("id" = Uuid, Path, description = "Audit log identifier")
    ),
    responses(
        (status = 200, description = "Audit log found", body = AuditLog),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Missing `audit_logs:read` authority"),
        (status = 404, description = "Audit log not found")
    ),
    security(("bearer_auth" = []))
)]
#[get("/audit-logs/{id}")]
pub async fn get_audit_log(
    ability: CurrentAbility,
    container: web::Data<AppContainer>,
    id: web::Path<Uuid>,
) -> AppResult<HttpResponse> {
    ability.authorize(AbilityAction::Read, AbilityResource::AuditLogs)?;
    let item = container
        .domain_audit_logs
        .find(&id.into_inner())
        .await
        .map_err(|e| AppError::from_diesel(e, "AuditLog"))?;
    Ok(HttpResponse::Ok().json(item))
}

/// The size ceiling of the JSON documents of an audit entry.
///
/// An unbounded `changes` document turns one admin write into an unbounded
/// audit row: the two documents are bounded alike.
const AUDIT_JSON_DOCUMENT_LIMIT_BYTES: usize = 64 * 1024;

fn audit_json_document_is_too_large(document: &serde_json::Value) -> bool {
    serde_json::to_string(document)
        .map(|serialized| serialized.len() > AUDIT_JSON_DOCUMENT_LIMIT_BYTES)
        .unwrap_or(true)
}

/// Create a new audit log entry.
///
/// Requires the `audit_logs:create` authority.
#[utoipa::path(
    post,
    path = "/api/v1/admin/audit-logs",
    tag = "audit_logs",
    request_body = NewAuditLog,
    responses(
        (status = 201, description = "Audit log created", body = AuditLog),
        (status = 400, description = "Validation error"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Missing `audit_logs:create` authority")
    ),
    security(("bearer_auth" = []))
)]
#[post("/audit-logs")]
pub async fn create_audit_log(
    req: HttpRequest,
    ability: CurrentAbility,
    container: web::Data<AppContainer>,
    user: AuthUser,
    body: web::Json<NewAuditLog>,
) -> AppResult<HttpResponse> {
    ability.authorize(AbilityAction::Create, AbilityResource::AuditLogs)?;
    let mut payload = body.into_inner();

    // SECURITY: attribution must come from the authenticated request, not
    // the body. Forging any of these fields would poison the audit trail
    // the hash chain vouches for.
    payload.actor_user_id = Some(user.claims().sub);
    payload.ip_address = req.peer_addr().and_then(|addr| {
        let prefix_len = if addr.ip().is_ipv4() { 32 } else { 128 };
        format!("{}/{}", addr.ip(), prefix_len).parse().ok()
    });
    payload.request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value.trim()).ok());
    payload.actor_role_snapshot = Some(
        match crate::authz::effective_role::effective_role(&ability) {
            crate::models::role::UserRole::Admin => "admin",
            crate::models::role::UserRole::Operator => "operator",
            _ => "user:self",
        }
        .to_string(),
    );
    payload.action = sanitize_input(&strip_html(&payload.action));
    payload.resource_type = sanitize_input(&strip_html(&payload.resource_type));
    payload.user_agent = payload
        .user_agent
        .as_ref()
        .map(|value| sanitize_input(&strip_html(value)))
        .filter(|value| !value.trim().is_empty());
    payload
        .validate()
        .map_err(|error| AppError::Validation(first_validation_error_message(&error)))?;
    if audit_json_document_is_too_large(&payload.changes)
        || audit_json_document_is_too_large(&payload.metadata)
    {
        return Err(AppError::Validation(
            t!("audit_logs.validation.document_too_large").into_owned(),
        ));
    }
    let created = container
        .domain_audit_logs
        .create(&payload)
        .await
        .map_err(AppError::Database)?;
    Ok(HttpResponse::Created().json(created))
}

pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.service(list_audit_logs)
        .service(get_audit_log)
        .service(create_audit_log);
}

#[cfg(test)]
pub fn test_config(cfg: &mut web::ServiceConfig) {
    cfg.service(web::scope("/admin").configure(config));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[actix_web::test]
    async fn a_request_body_cannot_set_the_chain_fields() {
        // The hash chain is the repository's to compute: a posted `prev_hash`
        // or `hash` is ignored, so a client cannot place an entry at an
        // arbitrary position of the chain.
        let payload: crate::models::audit_log::NewAuditLog = serde_json::from_str(
            r#"{
                "action": "user.created",
                "resource_type": "user",
                "changes": {},
                "metadata": {},
                "prev_hash": "forged-prev",
                "hash": "forged-hash"
            }"#,
        )
        .expect("the payload deserializes");
        assert!(payload.prev_hash.is_none());
        assert!(payload.hash.is_empty());
    }

    #[actix_web::test]
    async fn an_oversized_json_document_is_refused() {
        // An unbounded `changes` document turns one admin write into an
        // unbounded audit row: the two documents are bounded alike.
        let oversized: serde_json::Value = serde_json::json!({ "payload": "x".repeat(70 * 1024) });
        assert!(audit_json_document_is_too_large(&oversized));
        assert!(audit_json_document_is_too_large(&serde_json::json!({
            "changes": { "nested": "y".repeat(65 * 1024) }
        })));

        let ordinary: serde_json::Value =
            serde_json::json!({ "before": null, "after": { "email": "a@b.c" } });
        assert!(!audit_json_document_is_too_large(&ordinary));
    }

    use actix_web::HttpMessage;
    use actix_web::body::to_bytes;
    use actix_web::http::StatusCode;
    use actix_web::{App, test, web};
    use serde_json::{Value, json};
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::{audit_json_document_is_too_large, test_config};
    use crate::authz::test_helpers::ability_from_codes;
    use crate::middleware::auth::{Claims, create_token};
    use crate::models::audit_log::AuditLog;
    use crate::repositories::audit_logs_repository::MockIAuditLogRepository;
    use crate::repositories::mocks::mock_container;

    fn test_token() -> String {
        create_token(
            Uuid::new_v4(),
            Uuid::new_v4(),
            1,
            "",
            3600,
            crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE,
        )
        .unwrap()
    }

    fn test_claims() -> Claims {
        Claims {
            sub: Uuid::new_v4(),
            profile_id: Uuid::new_v4(),
            role: crate::models::role::ROLE_ADMIN.as_i32(),
            token_use: "access".to_string(),
            exp: 0,
            iat: 0,
            nbf: 0,
            aud: crate::middleware::auth::DEFAULT_TOKEN_AUDIENCE.to_string(),
            jti: None,
            credential_version: None,
        }
    }

    #[actix_web::test]
    async fn a_request_body_cannot_set_the_attribution_fields() {
        // The ip, request id and actor snapshot are attribution: they come
        // from the request and the authenticated ability, never the body.
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured_in_repo = captured.clone();

        let mut container = mock_container();
        let mut repo = MockIAuditLogRepository::new();
        repo.expect_create().times(1).returning(move |payload| {
            let created = AuditLog {
                id: Uuid::new_v4(),
                actor_user_id: payload.actor_user_id,
                actor_role_snapshot: payload.actor_role_snapshot.clone(),
                action: payload.action.clone(),
                resource_type: payload.resource_type.clone(),
                resource_id: payload.resource_id,
                ip_address: payload.ip_address,
                user_agent: payload.user_agent.clone(),
                request_id: payload.request_id,
                changes: payload.changes.clone(),
                metadata: payload.metadata.clone(),
                created_at: OffsetDateTime::now_utc(),
                prev_hash: None,
                hash: "a".repeat(64),
                anchor_hmac: None,
            };
            *captured_in_repo.lock().unwrap() = Some(payload.clone());
            Ok(created)
        });
        container.domain_audit_logs = Arc::new(repo);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .configure(test_config),
        )
        .await;

        let subject = Uuid::new_v4();
        let header_request_id = Uuid::new_v4();
        let forged_request_id = Uuid::new_v4();
        let req = test::TestRequest::post()
            .uri("/admin/audit-logs")
            .peer_addr("203.0.113.9:4321".parse().expect("peer addr parses"))
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {}", test_token()),
            ))
            .insert_header(("x-request-id", header_request_id.to_string()))
            .set_json(json!({
                "action": "user.created",
                "resource_type": "user",
                "changes": {},
                "metadata": {},
                "ip_address": "198.51.100.1/32",
                "request_id": forged_request_id.to_string(),
                "actor_role_snapshot": "forged-snapshot"
            }))
            .to_request();
        req.extensions_mut().insert(test_claims());
        req.extensions_mut()
            .insert(ability_from_codes(subject, &["audit_logs:create"]));
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let stored = captured.lock().unwrap().clone().expect("payload captured");
        assert_eq!(
            stored.ip_address.map(|ip| ip.to_string()),
            Some("203.0.113.9/32".to_string()),
            "the ip comes from the peer address, not the body"
        );
        assert_eq!(
            stored.request_id,
            Some(header_request_id),
            "the request id comes from the header, not the body"
        );
        assert_ne!(
            stored.actor_role_snapshot.as_deref(),
            Some("forged-snapshot"),
            "the actor snapshot is derived server-side"
        );
        assert!(
            stored.actor_user_id.is_some(),
            "the actor comes from the claims"
        );
    }

    #[actix_web::test]
    async fn list_audit_logs_returns_forbidden_without_read_authority() {
        let container = mock_container();
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .configure(test_config),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/admin/audit-logs")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {}", test_token()),
            ))
            .to_request();
        req.extensions_mut()
            .insert(ability_from_codes(Uuid::new_v4(), &[]));
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[actix_web::test]
    async fn list_audit_logs_returns_ok_with_read_authority() {
        use crate::utils::pagination::PaginatedResponse;

        let mut container = mock_container();
        let mut repo = MockIAuditLogRepository::new();
        repo.expect_list_paginated().times(1).returning(|_, _| {
            Ok(PaginatedResponse::new(
                vec![AuditLog {
                    id: Uuid::new_v4(),
                    actor_user_id: Some(Uuid::new_v4()),
                    actor_role_snapshot: Some("admin".to_string()),
                    action: "create".to_string(),
                    resource_type: "User".to_string(),
                    resource_id: Some(Uuid::new_v4()),
                    ip_address: None,
                    user_agent: None,
                    request_id: None,
                    changes: json!({}),
                    metadata: json!({}),
                    created_at: OffsetDateTime::now_utc(),
                    prev_hash: None,
                    hash: "a".repeat(64),
                    anchor_hmac: None,
                }],
                1,
                1,
                20,
            ))
        });
        container.domain_audit_logs = Arc::new(repo);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .configure(test_config),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/admin/audit-logs")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {}", test_token()),
            ))
            .to_request();
        req.extensions_mut()
            .insert(ability_from_codes(Uuid::new_v4(), &["audit_logs:read"]));
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = to_bytes(resp.into_body()).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["data"].as_array().map(|items| items.len()), Some(1));
    }

    #[actix_web::test]
    async fn create_audit_log_strips_html_from_text_fields() {
        use crate::models::audit_log::NewAuditLog;

        let mut container = mock_container();
        let mut repo = MockIAuditLogRepository::new();
        repo.expect_create()
            .times(1)
            .returning(|payload: &NewAuditLog| {
                assert!(!payload.action.contains("<script>"));
                assert!(payload.action.contains("user.create"));
                assert!(
                    payload
                        .actor_role_snapshot
                        .as_ref()
                        .map(|s| !s.contains("<img"))
                        .unwrap_or(true)
                );
                assert!(
                    payload
                        .user_agent
                        .as_ref()
                        .map(|s| !s.contains("<script>"))
                        .unwrap_or(true)
                );
                Ok(AuditLog {
                    id: Uuid::new_v4(),
                    actor_user_id: payload.actor_user_id,
                    actor_role_snapshot: payload.actor_role_snapshot.clone(),
                    action: payload.action.clone(),
                    resource_type: payload.resource_type.clone(),
                    resource_id: payload.resource_id,
                    ip_address: None,
                    user_agent: payload.user_agent.clone(),
                    request_id: None,
                    changes: json!({}),
                    metadata: json!({}),
                    created_at: OffsetDateTime::now_utc(),
                    prev_hash: None,
                    hash: "a".repeat(64),
                    anchor_hmac: None,
                })
            });
        container.domain_audit_logs = Arc::new(repo);

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(container))
                .configure(test_config),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/admin/audit-logs")
            .insert_header((
                actix_web::http::header::AUTHORIZATION,
                format!("Bearer {}", test_token()),
            ))
            .set_json(json!({
                "actor_user_id": Uuid::new_v4(),
                "actor_role_snapshot": "<img src=x onerror=alert(1)>admin",
                "action": "user.<script>alert(1)</script>create",
                "resource_type": "User",
                "user_agent": "<script>x</script>Mozilla/5.0",
                "changes": {},
                "metadata": {},
                "hash": "a".repeat(64),
            }))
            .to_request();
        req.extensions_mut().insert(test_claims());
        req.extensions_mut()
            .insert(ability_from_codes(Uuid::new_v4(), &["audit_logs:create"]));
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
}
