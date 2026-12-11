use rand::Rng;
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::sleep;
use tracing::{info, warn};

const MAX_RETRIES: u32 = 4;
const BASE_BACKOFF_MS: u64 = 750;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

fn attach_waha_auth(req: RequestBuilder, api_key: Option<&str>) -> RequestBuilder {
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req.header("X-Api-Key", key)
            .header("Authorization", format!("Bearer {}", key))
    } else {
        req
    }
}

fn parse_retry_after(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.min(60)))
}

fn jittered_backoff(attempt: u32) -> Duration {
    let exp = BASE_BACKOFF_MS.saturating_mul(1u64 << attempt.min(5));
    let jitter: u64 = rand::thread_rng().gen_range(0..=400);
    Duration::from_millis((exp + jitter).min(30_000))
}

pub async fn send_whatsapp_text(
    client: &Client,
    waha_url: &str,
    session: &str,
    api_key: Option<&str>,
    chat_id: &str,
    text: &str,
) -> Result<(), String> {
    let url = format!("{}/api/sendText", waha_url.trim_end_matches('/'));
    let payload = json!({
        "session": session,
        "chatId": chat_id,
        "text": text,
    });

    for attempt in 0..=MAX_RETRIES {
        let req = attach_waha_auth(
            client.post(&url).timeout(REQUEST_TIMEOUT).json(&payload),
            api_key,
        );

        match req.send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => {
                let status = resp.status();
                let transient = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                if transient && attempt < MAX_RETRIES {
                    let wait = parse_retry_after(&resp).unwrap_or_else(|| jittered_backoff(attempt));
                    warn!(status = %status, attempt = attempt + 1, wait_ms = wait.as_millis(), "WAHA transient error; retrying");
                    sleep(wait).await;
                    continue;
                }
                return Err(format!("WAHA sendText failed with HTTP {}", status));
            }
            Err(err) => {
                if attempt < MAX_RETRIES {
                    let wait = jittered_backoff(attempt);
                    warn!(error = %err, attempt = attempt + 1, wait_ms = wait.as_millis(), "WAHA network error; retrying");
                    sleep(wait).await;
                    continue;
                }
                return Err(format!("WAHA sendText failed after retries: {}", err));
            }
        }
    }

    Err("WAHA sendText exhausted retries".to_string())
}

/// Checks `/api/sessions/{session}` and self-heals STOPPED or FAILED sessions
/// by calling `/start` or `/restart`.
pub async fn check_or_heal_waha_session(
    client: &Client,
    waha_url: &str,
    session: &str,
    api_key: Option<&str>,
) -> Result<String, String> {
    let base = waha_url.trim_end_matches('/');
    let status_url = format!("{}/api/sessions/{}", base, session);

    let resp = attach_waha_auth(client.get(&status_url).timeout(REQUEST_TIMEOUT), api_key)
        .send()
        .await
        .map_err(|e| format!("WAHA status check failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("WAHA session status HTTP {}", resp.status()));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("WAHA session status JSON parse error: {}", e))?;

    let state = body["status"]
        .as_str()
        .unwrap_or("UNKNOWN")
        .to_uppercase();

    match state.as_str() {
        "STOPPED" => {
            warn!(session = %session, "WAHA session STOPPED; calling /start");
            let start_url = format!("{}/api/sessions/{}/start", base, session);
            let _ = attach_waha_auth(client.post(&start_url).timeout(REQUEST_TIMEOUT), api_key)
                .send()
                .await;
            Ok("HEALED_START".to_string())
        }
        "FAILED" => {
            warn!(session = %session, "WAHA session FAILED; calling /restart");
            let restart_url = format!("{}/api/sessions/{}/restart", base, session);
            let _ = attach_waha_auth(client.post(&restart_url).timeout(REQUEST_TIMEOUT), api_key)
                .send()
                .await;
            Ok("HEALED_RESTART".to_string())
        }
        other => {
            info!(session = %session, state = %other, "WAHA session healthy");
            Ok(other.to_string())
        }
    }
}
