use crate::config::AppConfig;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const MODEL_COOLDOWN: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_KEYFRAMES: usize = 3;
const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per frame
pub const FALLBACK_SUMMARY: &str = "[AI summary unavailable - check snapshot]";

fn vlm_cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_in_cooldown(model: &str) -> bool {
    let map = vlm_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.get(model)
        .map(|until| Instant::now() < *until)
        .unwrap_or(false)
}

fn mark_cooldown(model: &str) {
    let mut map = vlm_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(model.to_string(), Instant::now() + MODEL_COOLDOWN);
}

/// Summarize CCTV surveillance activity via Omniroute with per-model 120s cooldown fallback.
/// Family events are explicitly skipped and never sent to external VLM endpoints.
pub async fn summarize_activity(
    client: &Client,
    config: &AppConfig,
    event_category: &str,
    camera_name: &str,
    keyframes: &[Vec<u8>],
) -> String {
    if event_category.eq_ignore_ascii_case("family") {
        info!(camera = %camera_name, "Skipping VLM summary for family event");
        return "Family member recognized.".to_string();
    }

    let valid_frames: Vec<&Vec<u8>> = keyframes
        .iter()
        .filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_FRAME_BYTES)
        .take(MAX_KEYFRAMES)
        .collect();

    if valid_frames.is_empty() {
        return FALLBACK_SUMMARY.to_string();
    }

    let mut content_parts: Vec<Value> = vec![json!({
        "type": "text",
        "text": format!(
            "Describe what is happening at Sarita Grill Udhyog workshop camera '{}' in 1 concise factual sentence.",
            camera_name
        )
    })];

    for frame in valid_frames {
        let encoded = BASE64.encode(frame);
        content_parts.push(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:image/jpeg;base64,{}", encoded)
            }
        }));
    }

    let (healthy, cooled): (Vec<String>, Vec<String>) = config
        .omniroute_models
        .iter()
        .cloned()
        .partition(|m| !is_in_cooldown(m));
    let ordered = [healthy, cooled].concat();

    let endpoint = format!("{}/chat/completions", config.omniroute_base_url);

    for model in ordered {
        let payload = json!({
            "model": model,
            "max_tokens": 120,
            "temperature": 0.2,
            "messages": [
                {
                    "role": "user",
                    "content": content_parts
                }
            ]
        });

        let mut req = client.post(&endpoint).timeout(REQUEST_TIMEOUT).json(&payload);
        if !config.omniroute_api_key.is_empty() {
            req = req.bearer_auth(&config.omniroute_api_key);
        }

        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<Value>().await {
                    if let Some(text) = body["choices"][0]["message"]["content"].as_str() {
                        let cleaned = text.trim();
                        if !cleaned.is_empty() {
                            return cleaned.to_string();
                        }
                    }
                }
                warn!(model = %model, "VLM returned empty response; trying next model");
            }
            Ok(resp) => {
                let status = resp.status();
                if status.as_u16() == 429 || status.is_server_error() {
                    mark_cooldown(&model);
                }
                warn!(model = %model, status = %status, "VLM HTTP error; applying cooldown if transient");
            }
            Err(err) => {
                mark_cooldown(&model);
                warn!(model = %model, error = %err, "VLM timeout/network error; applying 120s cooldown");
            }
        }
    }

    FALLBACK_SUMMARY.to_string()
}
