use actix_web::web::Bytes;
use futures::StreamExt;

/// Webhook payloads are small JSON events; anything beyond this is not a
/// legitimate delivery and must not be buffered into memory.
pub(crate) const MAX_WEBHOOK_BODY_BYTES: usize = 1_048_576;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WebhookBodyError {
    TooLarge,
    ReadFailed,
}

/// Read a request body under a hard size cap.
///
/// A chunk error fails the read instead of silently dropping bytes (the
/// signature would otherwise be checked over a truncated payload), and
/// the cap bounds memory before the signature check runs.
pub(crate) async fn read_body_with_limit<S, E>(
    mut body: S,
    max_bytes: usize,
) -> Result<Bytes, WebhookBodyError>
where
    S: StreamExt<Item = Result<Bytes, E>> + Unpin,
{
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        let bytes = chunk.map_err(|_| WebhookBodyError::ReadFailed)?;
        if out.len() + bytes.len() > max_bytes {
            return Err(WebhookBodyError::TooLarge);
        }
        out.extend_from_slice(&bytes);
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;
    use actix_web::web::Bytes;
    use futures::stream;

    #[actix_web::test]
    async fn chunks_under_the_cap_join_into_one_body() {
        let body = stream::iter([
            Ok::<_, Infallible>(Bytes::from_static(b"{\"a\":")),
            Ok(Bytes::from_static(b"1}")),
        ]);

        let read = read_body_with_limit(body, 16).await.expect("reads");
        assert_eq!(read.as_ref(), b"{\"a\":1}");
    }

    #[actix_web::test]
    async fn a_body_over_the_cap_is_refused() {
        let body = stream::iter([
            Ok::<_, Infallible>(Bytes::from(vec![b'x'; 10])),
            Ok(Bytes::from(vec![b'x'; 10])),
        ]);

        let err = read_body_with_limit(body, 16).await.unwrap_err();
        assert_eq!(err, WebhookBodyError::TooLarge);
    }

    #[actix_web::test]
    async fn a_stream_error_fails_the_read() {
        let body = stream::iter([Err::<Bytes, std::io::Error>(std::io::Error::other("boom"))]);

        let err = read_body_with_limit(body, 16).await.unwrap_err();
        assert_eq!(err, WebhookBodyError::ReadFailed);
    }
}
