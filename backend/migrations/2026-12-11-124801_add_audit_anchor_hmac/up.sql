-- HMAC anchor of the audit hash chain: each row carries
-- HMAC(secret, prev_anchor | hash | created_at), so a writer with
-- database access but without the application secret cannot forge or
-- truncate history undetected. NULL on rows written before the anchor
-- existed; the backfill binary fills them in chain order.
ALTER TABLE audit_logs ADD COLUMN anchor_hmac VARCHAR(64);
