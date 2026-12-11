use diesel::{Insertable, Queryable, Selectable};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::schema::api_keys;

/// Privilege level of a database-backed API key, stored as its SMALLINT
/// discriminant. The Rust enum is the source of truth; the database does
/// not validate the list of values.
#[repr(i16)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    diesel::FromSqlRow,
    diesel::AsExpression,
)]
#[diesel(sql_type = diesel::sql_types::SmallInt)]
pub enum ApiKeyScope {
    /// Every API surface (bootstrap/env keys behave as this).
    Full = 0,
    /// The general API as called through the frontend proxy: everything
    /// except the API-key-only surfaces (metrics, docs).
    Proxy = 1,
    /// The Prometheus metrics endpoint only (plus every surface below,
    /// which is currently just this one).
    Metrics = 2,
    /// The Swagger UI / OpenAPI docs mount only.
    Docs = 3,
}

impl ApiKeyScope {
    /// Whether a key holding this scope may call a surface that requires
    /// `required`. `Full` passes everywhere; `Proxy` is the general API
    /// requirement, so any valid key scoped for general use passes it.
    pub fn allows(self, required: ApiKeyScope) -> bool {
        match required {
            ApiKeyScope::Full => self == ApiKeyScope::Full,
            ApiKeyScope::Proxy => matches!(self, ApiKeyScope::Full | ApiKeyScope::Proxy),
            ApiKeyScope::Metrics => matches!(self, ApiKeyScope::Full | ApiKeyScope::Metrics),
            ApiKeyScope::Docs => matches!(self, ApiKeyScope::Full | ApiKeyScope::Docs),
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Some(ApiKeyScope::Full),
            "proxy" => Some(ApiKeyScope::Proxy),
            "metrics" => Some(ApiKeyScope::Metrics),
            "docs" => Some(ApiKeyScope::Docs),
            _ => None,
        }
    }

    pub fn from_i16(value: i16) -> Option<Self> {
        match value {
            0 => Some(ApiKeyScope::Full),
            1 => Some(ApiKeyScope::Proxy),
            2 => Some(ApiKeyScope::Metrics),
            3 => Some(ApiKeyScope::Docs),
            _ => None,
        }
    }

    pub fn as_i16(self) -> i16 {
        self as i16
    }

    pub fn label(self) -> &'static str {
        match self {
            ApiKeyScope::Full => "full",
            ApiKeyScope::Proxy => "proxy",
            ApiKeyScope::Metrics => "metrics",
            ApiKeyScope::Docs => "docs",
        }
    }
}

impl diesel::deserialize::FromSql<diesel::sql_types::SmallInt, diesel::pg::Pg> for ApiKeyScope {
    fn from_sql(value: diesel::pg::PgValue<'_>) -> diesel::deserialize::Result<Self> {
        let discriminant = <i16 as diesel::deserialize::FromSql<
            diesel::sql_types::SmallInt,
            diesel::pg::Pg,
        >>::from_sql(value)?;
        Self::from_i16(discriminant)
            .ok_or_else(|| format!("unknown ApiKeyScope discriminant {discriminant}").into())
    }
}

impl diesel::serialize::ToSql<diesel::sql_types::SmallInt, diesel::pg::Pg> for ApiKeyScope {
    fn to_sql<'b>(
        &'b self,
        out: &mut diesel::serialize::Output<'b, '_, diesel::pg::Pg>,
    ) -> diesel::serialize::Result {
        use std::io::Write as _;
        let discriminant = self.as_i16();
        out.write_all(&discriminant.to_be_bytes())
            .map(|()| diesel::serialize::IsNull::No)
            .map_err(|err| Box::new(err) as Box<_>)
    }
}

impl std::fmt::Display for ApiKeyScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// SHA-256 hex digest of a plaintext API key, the only form stored.
pub fn api_key_digest(plaintext: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(plaintext.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Serialize, Deserialize, Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = api_keys)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub struct ApiKey {
    pub id: Uuid,
    pub label: String,
    #[serde(skip_serializing)]
    pub key_digest: String,
    pub scope: ApiKeyScope,
    #[serde(with = "crate::utils::wire_time::option")]
    pub expires_at: Option<OffsetDateTime>,
    #[serde(with = "crate::utils::wire_time::option")]
    pub revoked_at: Option<OffsetDateTime>,
    #[serde(with = "crate::utils::wire_time::option")]
    pub last_used_at: Option<OffsetDateTime>,
    #[serde(with = "crate::utils::wire_time::datetime")]
    pub created_at: OffsetDateTime,
    #[serde(with = "crate::utils::wire_time::datetime")]
    pub updated_at: OffsetDateTime,
}

#[derive(Serialize, Deserialize, Debug, Clone, Insertable)]
#[diesel(table_name = api_keys)]
pub struct NewApiKey {
    pub label: String,
    #[serde(skip_deserializing)]
    pub key_digest: String,
    pub scope: ApiKeyScope,
    #[serde(with = "crate::utils::wire_time::option")]
    pub expires_at: Option<OffsetDateTime>,
}
