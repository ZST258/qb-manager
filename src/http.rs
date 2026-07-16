//! Bounded HTTP response-body reads.
//!
//! `reqwest::Response::text` and `bytes` collect the complete body before returning.  qBittorrent
//! and Telegram are normally trusted, small endpoints, but a broken reverse proxy or compromised
//! endpoint must not be able to make the long-running daemon allocate an unbounded response.

use anyhow::{bail, Context, Result};
use reqwest::Response;

/// Read a response body while retaining at most `limit` bytes.
///
/// The content length is only an early rejection hint; the streaming counter is authoritative so
/// chunked responses and incorrect `Content-Length` headers are covered as well.
pub async fn read_body_limited(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("HTTP response body exceeds {limit} byte limit");
    }

    let mut body = Vec::with_capacity(
        response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0)
            .min(limit),
    );
    while let Some(chunk) = response.chunk().await.context("read HTTP response body")? {
        let next_len = body
            .len()
            .checked_add(chunk.len())
            .context("HTTP response body length overflow")?;
        if next_len > limit {
            bail!("HTTP response body exceeds {limit} byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Decode a bounded UTF-8 response body.
pub async fn read_text_limited(response: Response, limit: usize) -> Result<String> {
    String::from_utf8(read_body_limited(response, limit).await?)
        .context("HTTP response body is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    async fn response(body: &'static [u8], advertised_length: Option<usize>) -> reqwest::Response {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            match advertised_length {
                Some(length) => write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                )
                .unwrap(),
                None => write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap(),
            }
            stream.write_all(body).unwrap();
        });

        reqwest::get(endpoint).await.unwrap()
    }

    #[tokio::test]
    async fn accepts_body_at_limit() {
        let body = read_body_limited(response(b"12345", Some(5)).await, 5)
            .await
            .unwrap();
        assert_eq!(body, b"12345");
    }

    #[tokio::test]
    async fn rejects_advertised_oversize_before_collecting() {
        let error = read_body_limited(response(b"12345", Some(5)).await, 4)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds 4 byte limit"));
    }

    #[tokio::test]
    async fn rejects_chunked_or_close_delimited_oversize() {
        let error = read_body_limited(response(b"12345", None).await, 4)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds 4 byte limit"));
    }
}
