use diesel::prelude::*;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::schema::magic_link_tokens;

#[derive(Debug, Clone, Queryable, Selectable, Serialize, Deserialize)]
#[diesel(table_name = magic_link_tokens)]
pub struct MagicLinkToken {
    pub id: Uuid,
    pub user_id: Uuid,
    #[serde(skip_serializing)]
    pub token_digest: String,
    pub request_ip: Option<IpNet>,
    pub user_agent: Option<String>,
    #[serde(with = "crate::utils::wire_time::datetime")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "crate::utils::wire_time::option")]
    pub consumed_at: Option<OffsetDateTime>,
    #[serde(with = "crate::utils::wire_time::datetime")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = magic_link_tokens)]
pub struct NewMagicLinkToken {
    pub user_id: Uuid,
    pub token_digest: String,
    pub request_ip: Option<IpNet>,
    pub user_agent: Option<String>,
    pub expires_at: OffsetDateTime,
    pub consumed_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

impl NewMagicLinkToken {
    pub fn new(
        user_id: Uuid,
        token_digest: String,
        request_ip: Option<IpNet>,
        user_agent: Option<String>,
        expires_at: OffsetDateTime,
    ) -> Self {
        Self {
            user_id,
            token_digest,
            request_ip,
            user_agent,
            expires_at,
            consumed_at: None,
            created_at: OffsetDateTime::now_utc(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializing_a_magic_link_token_never_exposes_its_digest() {
        let token = MagicLinkToken {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            token_digest: "digest-that-must-not-leak".to_string(),
            request_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc(),
            consumed_at: None,
            created_at: OffsetDateTime::now_utc(),
        };

        let json = serde_json::to_string(&token).expect("serializes");
        assert!(
            !json.contains("token_digest") && !json.contains("digest-that-must-not-leak"),
            "the digest is a credential equivalent and stays server-side: {json}"
        );
    }
}
