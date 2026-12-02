//! Remote HTTP image fetcher for `hylki`'s GPUI `HttpClient`.

use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::Semaphore;

const MAX_BYTES: u64 = 50 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_CONCURRENT_FETCHES: u32 = 8;
static FETCH_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_FETCHES as usize);

fn is_http_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Fetch `url` over HTTP/HTTPS and return `(status, content_type, body_bytes)`.
/// Routes via live system/env proxy (`proxy::public_agent_builder`), blocks SSRF private/loopback IPs,
/// and validates every redirect target against the same SSRF guard.
pub fn fetch_remote_image(url: &str) -> Result<(u16, String, Vec<u8>), String> {
    if !is_http_url(url) {
        return Err(format!("unsupported remote image scheme: {url}"));
    }

    let mut current_url = url.to_string();
    let response = loop_redirects(&mut current_url)?;

    let status = response.status();
    let content_type = response.header("Content-Type").unwrap_or("").to_string();
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("remote image exceeds 50 MiB limit".to_string());
    }

    Ok((status, content_type, bytes))
}

fn loop_redirects(current_url: &mut String) -> Result<ureq::Response, String> {
    for hop in 0..=MAX_REDIRECTS {
        let (builder, _) = crate::proxy::public_agent_builder(current_url)?;
        let agent = builder
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirects(0)
            .build();
        let resp = match agent
            .get(current_url)
            .set("Accept", "image/*,*/*;q=0.8")
            .call()
        {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) => {
                if (300..400).contains(&code) {
                    if let Some(loc) = resp.header("Location") {
                        if hop == MAX_REDIRECTS {
                            return Err("too many redirects".to_string());
                        }
                        let base = url::Url::parse(current_url).map_err(|e| e.to_string())?;
                        let next = base.join(loc).map_err(|e| e.to_string())?;
                        if !is_http_url(next.as_str()) {
                            return Err("blocked redirect to non-http scheme".to_string());
                        }
                        *current_url = next.to_string();
                        continue;
                    }
                }
                return Ok(resp);
            }
            Err(ureq::Error::Transport(err)) => return Err(err.to_string()),
        };
        if (300..400).contains(&resp.status()) {
            if let Some(loc) = resp.header("Location") {
                if hop == MAX_REDIRECTS {
                    return Err("too many redirects".to_string());
                }
                let base = url::Url::parse(current_url).map_err(|e| e.to_string())?;
                let next = base.join(loc).map_err(|e| e.to_string())?;
                if !is_http_url(next.as_str()) {
                    return Err("blocked redirect to non-http scheme".to_string());
                }
                *current_url = next.to_string();
                continue;
            }
        }
        return Ok(resp);
    }
    Err("too many redirects".to_string())
}

pub type RemoteImageFuture =
    Pin<Box<dyn Future<Output = Result<(u16, String, Vec<u8>), String>> + Send + 'static>>;

/// Async wrapper around [`fetch_remote_image`] running on a background thread
/// so GPUI's foreground event loop is never blocked.
pub fn fetch_remote_image_async(url: String) -> RemoteImageFuture {
    Box::pin(async move {
        let permit = FETCH_SLOTS.acquire().await.map_err(|e| e.to_string())?;
        let (tx, rx) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("kitemail-remote-img".to_string())
            .spawn(move || {
                // A canceled caller can drop the receiver while this request is still running.
                let _permit = permit;
                let _ = tx.send(fetch_remote_image(&url));
            })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[test]
    fn rejects_non_http_schemes() {
        assert!(fetch_remote_image("file:///C:/secret.png").is_err());
        assert!(fetch_remote_image("javascript:alert(1)").is_err());
        assert!(fetch_remote_image("http://127.0.0.1:8080/a.png").is_err());
        assert!(fetch_remote_image("http://169.254.169.254/latest").is_err());
        assert!(fetch_remote_image("http://localhost/a.png").is_err());
        assert!(is_http_url("https://example.com/a.png"));
        assert!(is_http_url("HTTP://example.com/a.png"));
    }

    #[test]
    fn waits_for_a_slot_before_starting_another_fetch() {
        let _permits = FETCH_SLOTS
            .try_acquire_many(MAX_CONCURRENT_FETCHES)
            .unwrap();
        assert!(fetch_remote_image_async("https://example.com/a.png".into())
            .now_or_never()
            .is_none());
    }
}
