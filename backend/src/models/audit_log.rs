use diesel::{AsChangeset, Insertable, Queryable, Selectable};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use crate::db::schema::audit_logs;

#[derive(Serialize, Deserialize, Debug, Clone, Queryable, Selectable, ToSchema)]
#[diesel(table_name = audit_logs)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct AuditLog {
    #[serde(default)]
    pub id: Uuid,
    pub actor_user_id: Option<Uuid>,
    pub actor_role_snapshot: Option<String>,
    pub action: String,
    pub resource_type: String,
    pub resource_id: Option<Uuid>,
    #[schema(value_type = Option<String>)]
    pub ip_address: Option<IpNet>,
    pub user_agent: Option<String>,
    pub request_id: Option<Uuid>,
    #[schema(value_type = Object)]
    pub changes: Value,
    #[schema(value_type = Object)]
    pub metadata: Value,
    #[serde(with = "crate::utils::wire_time::datetime")]
    pub created_at: OffsetDateTime,
    pub prev_hash: Option<String>,
    pub hash: String,
    pub anchor_hmac: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Insertable, AsChangeset, Validate, ToSchema)]
#[diesel(table_name = audit_logs)]
pub struct NewAuditLog {
    pub actor_user_id: Option<Uuid>,
    #[validate(length(max = 255))]
    pub actor_role_snapshot: Option<String>,
    #[validate(length(min = 1, max = 255))]
    pub action: String,
    #[validate(length(min = 1, max = 255))]
    pub resource_type: String,
    pub resource_id: Option<Uuid>,
    #[schema(value_type = Option<String>)]
    pub ip_address: Option<IpNet>,
    #[validate(length(max = 500))]
    pub user_agent: Option<String>,
    pub request_id: Option<Uuid>,
    #[schema(value_type = Object)]
    pub changes: Value,
    #[schema(value_type = Object)]
    pub metadata: Value,
    // The chain linkage is computed by the repository from the stored rows.
    // The fields stay on the insert model, but a request body cannot set
    // them: a client that posts `prev_hash`/`hash` would otherwise put an
    // arbitrary chain position on the wire, one verification change away
    // from a forged entry.
    #[serde(default, skip_deserializing)]
    pub prev_hash: Option<String>,
    #[serde(default, skip_deserializing)]
    pub hash: String,
    #[serde(default, skip_deserializing)]
    pub anchor_hmac: Option<String>,
}
