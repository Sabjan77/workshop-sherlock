use crate::config::AppConfig;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const MODEL_COOLDOWN: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn voice_cooldowns() -> &'static Mutex<HashMap<String, Instant>> {
    static COOLDOWNS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_model_in_cooldown(model: &str) -> bool {
    let map = voice_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.get(model)
        .map(|until| Instant::now() < *until)
        .unwrap_or(false)
}

fn mark_model_cooldown(model: &str) {
    let mut map = voice_cooldowns().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(model.to_string(), Instant::now() + MODEL_COOLDOWN);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceCommandRequest {
    pub transcript: String,
    #[serde(default = "default_lang")]
    pub language: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub gps_accuracy_m: Option<f64>,
    pub omniroute_url_override: Option<String>,
    pub omniroute_model_override: Option<String>,
    pub omniroute_api_key_override: Option<String>,
}

fn default_lang() -> String {
    "ne-NP".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedVoiceIntent {
    /// "dispatch" | "return" | "rename_group" | "status_summary" | "unknown"
    pub action: String,
    pub group_name: Option<String>,
    pub new_group_name: Option<String>,
    #[serde(default)]
    pub staff_names: Vec<String>,
    #[serde(default)]
    pub exclude_names: Vec<String>,
    pub owner_name: Option<String>,
    pub site_name: Option<String>,
    pub job_type: Option<String>,
    pub reply_en: String,
    pub reply_ne: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceParseOutcome {
    pub intent: ParsedVoiceIntent,
    pub model_used: String,
}

pub async fn parse_voice_command(
    client: &Client,
    config: &AppConfig,
    req: &VoiceCommandRequest,
    known_staff: &[String],
    known_groups: &[String],
) -> VoiceParseOutcome {
    let base_url = req
        .omniroute_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| config.omniroute_base_url.clone());

    let api_key = req
        .omniroute_api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&config.omniroute_api_key);

    let mut models: Vec<String> = Vec::new();
    if let Some(m) = req
        .omniroute_model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        models.push(m.to_string());
    }
    for m in &config.omniroute_models {
        if !models.contains(m) {
            models.push(m.clone());
        }
    }

    let system_prompt = format!(
        "You are the bilingual Nepali/English voice command router for Workshop Sherlock at Sarita Grill Udhyog (Kanakai-3, Jhapa, Nepal).\n\
         Known staff: [{}].\n\
         Known worker groups: [{}].\n\
         Extract ONLY valid JSON matching this schema:\n\
         {{\"action\":\"dispatch|return|rename_group|status_summary|unknown\",\
           \"group_name\":string|null,\"new_group_name\":string|null,\
           \"staff_names\":[string],\"exclude_names\":[string],\
           \"owner_name\":string|null,\"site_name\":string|null,\"job_type\":string|null,\
           \"reply_en\":string,\"reply_ne\":string}}\n\
         Rules:\n\
         - Understand Nepali Devanagari, Romanized Nepali (e.g. 'Group A lai Birtamod pathau', 'Prakash bahek'), and English.\n\
         - Never use em dashes.\n\
         - Keep replies short and clear for voice playback.",
        known_staff.join(", "),
        known_groups.join(", ")
    );

    // Try healthy models first, then cooldown fallback
    let (healthy, cooled): (Vec<String>, Vec<String>) = models
        .into_iter()
        .partition(|m| !is_model_in_cooldown(m));
    let ordered = [healthy, cooled].concat();

    let endpoint = if base_url.ends_with("/chat/completions") {
        base_url
    } else {
        format!("{}/chat/completions", base_url)
    };

    for model in ordered {
        let payload = json!({
            "model": model,
            "temperature": 0.1,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": format!("Language: {}\nTranscript: {}", req.language, req.transcript) }
            ]
        });

        let mut builder = client
            .post(&endpoint)
            .timeout(REQUEST_TIMEOUT)
            .json(&payload);

        if !api_key.is_empty() {
            builder = builder.bearer_auth(api_key);
        }

        match builder.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Some(content) = body["choices"][0]["message"]["content"].as_str() {
                        let cleaned = content
                            .trim()
                            .trim_start_matches("```json")
                            .trim_start_matches("```")
                            .trim_end_matches("```")
                            .trim();
                        if let Ok(intent) = serde_json::from_str::<ParsedVoiceIntent>(cleaned) {
                            info!(model = %model, action = %intent.action, "Omniroute parsed voice command");
                            return VoiceParseOutcome {
                                intent,
                                model_used: model,
                            };
                        }
                    }
                }
                warn!(model = %model, "Omniroute returned unparseable JSON; trying next model");
            }
            Ok(resp) => {
                let status = resp.status();
                if status.as_u16() == 429 || status.is_server_error() {
                    mark_model_cooldown(&model);
                }
                warn!(model = %model, status = %status, "Omniroute model failed; placing on cooldown if transient");
            }
            Err(err) => {
                mark_model_cooldown(&model);
                warn!(model = %model, error = %err, "Omniroute request error/timeout; placing on cooldown");
            }
        }
    }

    // Deterministic offline fallback parser so voice commands never break
    VoiceParseOutcome {
        intent: fallback_parse(&req.transcript, known_staff, known_groups),
        model_used: "local-deterministic-fallback".to_string(),
    }
}

fn fallback_parse(
    transcript: &str,
    known_staff: &[String],
    known_groups: &[String],
) -> ParsedVoiceIntent {
    let lower = transcript.to_lowercase();

    let matched_group = known_groups
        .iter()
        .find(|g| lower.contains(&g.to_lowercase()))
        .cloned();

    let mut staff_names = Vec::new();
    let mut exclude_names = Vec::new();
    for s in known_staff {
        let first = s.split_whitespace().next().unwrap_or(s).to_lowercase();
        if lower.contains(&first) {
            if lower.contains(&format!("without {}", first))
                || lower.contains(&format!("except {}", first))
                || lower.contains(&format!("{} bahek", first))
                || lower.contains(&format!("{} बाहेक", first))
            {
                exclude_names.push(s.clone());
            } else {
                staff_names.push(s.clone());
            }
        }
    }

    if lower.contains("return")
        || lower.contains("back")
        || lower.contains("fark")
        || transcript.contains("फर्क")
    {
        return ParsedVoiceIntent {
            action: "return".to_string(),
            group_name: matched_group.clone(),
            new_group_name: None,
            staff_names,
            exclude_names,
            owner_name: None,
            site_name: None,
            job_type: None,
            reply_en: format!(
                "Marked {} back at the workshop.",
                matched_group.unwrap_or_else(|| "selected staff".to_string())
            ),
            reply_ne: "छानिएका मिस्त्री कार्यशालामा फर्किएको दर्ता गरियो।".to_string(),
        };
    }

    if lower.contains("how many")
        || lower.contains("status")
        || lower.contains("kati")
        || transcript.contains("कति")
    {
        return ParsedVoiceIntent {
            action: "status_summary".to_string(),
            group_name: None,
            new_group_name: None,
            staff_names: vec![],
            exclude_names: vec![],
            owner_name: None,
            site_name: None,
            job_type: None,
            reply_en: "Checked current workshop floor and field crew status.".to_string(),
            reply_ne: "अहिलेको कार्यशाला र फिल्ड टोलीको अवस्था जाँच गरियो।".to_string(),
        };
    }

    if lower.contains("send")
        || lower.contains("dispatch")
        || lower.contains("field")
        || lower.contains("pathau")
        || transcript.contains("पठाउ")
        || transcript.contains("फिल्ड")
    {
        return ParsedVoiceIntent {
            action: "dispatch".to_string(),
            group_name: matched_group.clone(),
            new_group_name: None,
            staff_names,
            exclude_names,
            owner_name: Some("Walk-in Client".to_string()),
            site_name: Some("Phone GPS Site".to_string()),
            job_type: Some("Field Fabrication".to_string()),
            reply_en: format!(
                "Dispatched {} to field site with GPS.",
                matched_group.unwrap_or_else(|| "selected technicians".to_string())
            ),
            reply_ne: "छानिएको टोलीलाई जीपीएस सहित फिल्डमा पठाइयो।".to_string(),
        };
    }

    ParsedVoiceIntent {
        action: "unknown".to_string(),
        group_name: matched_group,
        new_group_name: None,
        staff_names,
        exclude_names,
        owner_name: None,
        site_name: None,
        job_type: None,
        reply_en: "Please say send Group A to a site, mark Group B returned, or ask who is on floor.".to_string(),
        reply_ne: "कृपया ग्रुप ए लाई फिल्ड पठाउनुहोस्, ग्रुप बी फर्कियो भन्नुहोस्, वा कति जना काममा छन् सोध्नुहोस्।".to_string(),
    }
}
