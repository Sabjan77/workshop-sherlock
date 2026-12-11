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

fn default_talk_back() -> bool {
    true
}

/// Incoming voice command payload from the browser.
/// NOTE: Omniroute API endpoints, models, and API keys are strictly server-side
/// in `.env` and are NEVER accepted from or exposed to the public frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceCommandRequest {
    pub transcript: String,
    #[serde(default = "default_talk_back")]
    pub talk_back_mode: bool,
    pub pending_intent: Option<ParsedVoiceIntent>,
    pub awaiting_slot: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub gps_accuracy_m: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedVoiceIntent {
    /// "dispatch" | "return" | "rename_group" | "status_summary" | "unknown"
    pub action: String,
    /// Auto-detected language: "ne" (Nepali Devanagari or Romanized Nepali) or "en"
    #[serde(default = "default_detected_lang")]
    pub detected_language: String,
    pub group_name: Option<String>,
    pub new_group_name: Option<String>,
    #[serde(default)]
    pub staff_names: Vec<String>,
    #[serde(default)]
    pub exclude_names: Vec<String>,
    pub owner_name: Option<String>,
    pub site_name: Option<String>,
    pub job_type: Option<String>,
    #[serde(default)]
    pub missing_slots: Vec<String>,
    pub follow_up_question_en: Option<String>,
    pub follow_up_question_ne: Option<String>,
    pub reply_en: String,
    pub reply_ne: String,
}

fn default_detected_lang() -> String {
    "en".to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceParseOutcome {
    pub intent: ParsedVoiceIntent,
    pub model_used: String,
}

/// Auto-detects Nepali (Devanagari script or Romanized Nepali keywords) vs English.
pub fn detect_transcript_language(transcript: &str) -> &'static str {
    if transcript
        .chars()
        .any(|c| ('\u{0900}'..='\u{097F}').contains(&c))
    {
        return "ne";
    }
    let lower = transcript.to_lowercase();
    let nepali_tokens = [
        "pathau", "pathaidinu", "fark", "bahek", "kati", "jana", "lai", "ko ", "ghar",
        "kam", "kaam", "thau", "yahi", "yahin", "chhan", "chan", "bata", "ma ",
    ];
    if nepali_tokens.iter().any(|tok| lower.contains(tok)) {
        "ne"
    } else {
        "en"
    }
}

/// Evaluates missing dispatch slots (owner_name, site_name) and populates bilingual follow-up prompts.
pub fn recompute_missing_slots(intent: &mut ParsedVoiceIntent) {
    intent.missing_slots.clear();
    intent.follow_up_question_en = None;
    intent.follow_up_question_ne = None;

    if intent.action != "dispatch" {
        return;
    }

    let has_owner = intent
        .owner_name
        .as_deref()
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let has_site = intent
        .site_name
        .as_deref()
        .map(str::trim)
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    if !has_owner {
        intent.missing_slots.push("owner".to_string());
    }
    if !has_site {
        intent.missing_slots.push("site".to_string());
    }

    if let Some(first_missing) = intent.missing_slots.first().map(String::as_str) {
        match first_missing {
            "owner" => {
                intent.follow_up_question_en =
                    Some("Who is the client or house owner for this job?".to_string());
                intent.follow_up_question_ne =
                    Some("यो कामको घरधनी वा ग्राहकको नाम के हो?".to_string());
            }
            "site" => {
                intent.follow_up_question_en = Some(
                    "Where is the work location? You can name the place or say use phone GPS."
                        .to_string(),
                );
                intent.follow_up_question_ne = Some(
                    "कामको स्थान कहाँ हो? ठाउँको नाम भन्नुहोस् वा फोनको जीपीएस प्रयोग गर्नुहोस् भन्नुहोस्।"
                        .to_string(),
                );
            }
            _ => {}
        }
    }
}

/// Merges a follow-up answer into an existing pending intent when talk-back mode asked a question.
fn merge_slot_answer(
    mut pending: ParsedVoiceIntent,
    slot: &str,
    answer: &str,
    has_gps: bool,
) -> ParsedVoiceIntent {
    let trimmed = answer.trim();
    let lower = trimmed.to_lowercase();
    let detected = detect_transcript_language(trimmed);
    pending.detected_language = detected.to_string();

    if !trimmed.is_empty() {
        match slot {
            "owner" => {
                if lower.contains("skip")
                    || lower.contains("walk in")
                    || lower.contains("unknown")
                    || trimmed.contains("थाहा छैन")
                {
                    pending.owner_name = Some("Walk-in Client".to_string());
                } else {
                    pending.owner_name = Some(trimmed.to_string());
                }
            }
            "site" => {
                if lower.contains("gps")
                    || lower.contains("here")
                    || lower.contains("current")
                    || lower.contains("phone")
                    || lower.contains("yahi")
                    || trimmed.contains("यही")
                    || trimmed.contains("जीपीएस")
                {
                    pending.site_name = Some(if has_gps {
                        "Phone GPS Location".to_string()
                    } else {
                        "Current Site (GPS)".to_string()
                    });
                } else {
                    pending.site_name = Some(trimmed.to_string());
                }
            }
            _ => {}
        }
    }

    recompute_missing_slots(&mut pending);

    if pending.missing_slots.is_empty() {
        let crew = pending
            .group_name
            .clone()
            .unwrap_or_else(|| "selected technicians".to_string());
        let site = pending
            .site_name
            .clone()
            .unwrap_or_else(|| "Phone GPS Site".to_string());
        let owner = pending
            .owner_name
            .clone()
            .unwrap_or_else(|| "Walk-in Client".to_string());
        pending.reply_en = format!("Dispatched {} to {} for {}.", crew, site, owner);
        pending.reply_ne = format!("{} लाई {} ({}) मा फिल्ड पठाइयो।", crew, site, owner);
    }

    pending
}

pub async fn parse_voice_command(
    client: &Client,
    config: &AppConfig,
    req: &VoiceCommandRequest,
    known_staff: &[String],
    known_groups: &[String],
) -> VoiceParseOutcome {
    // Handle multi-turn talk-back slot filling immediately when awaiting a specific slot
    if let (Some(pending), Some(slot)) = (req.pending_intent.clone(), req.awaiting_slot.as_deref()) {
        let merged = merge_slot_answer(
            pending,
            slot,
            &req.transcript,
            req.latitude.is_some() && req.longitude.is_some(),
        );
        return VoiceParseOutcome {
            intent: merged,
            model_used: "talk-back-slot-merge".to_string(),
        };
    }

    let detected_lang = detect_transcript_language(&req.transcript);
    let base_url = config.omniroute_base_url.trim_end_matches('/').to_string();
    let api_key = config.omniroute_api_key.as_str();
    let models = config.omniroute_models.clone();

    let system_prompt = format!(
        "You are the bilingual Nepali/English voice command router for Workshop Sherlock at Sarita Grill Udhyog (Kanakai-3, Jhapa, Nepal).\n\
         Known staff: [{}].\n\
         Known worker groups: [{}].\n\
         Auto-detect whether the user spoke Nepali (Devanagari or Romanized Nepali -> \"ne\") or English (\"en\").\n\
         Extract ONLY valid JSON matching this schema:\n\
         {{\"action\":\"dispatch|return|rename_group|status_summary|unknown\",\
           \"detected_language\":\"ne|en\",\
           \"group_name\":string|null,\"new_group_name\":string|null,\
           \"staff_names\":[string],\"exclude_names\":[string],\
           \"owner_name\":string|null,\"site_name\":string|null,\"job_type\":string|null,\
           \"missing_slots\":[string],\
           \"follow_up_question_en\":string|null,\"follow_up_question_ne\":string|null,\
           \"reply_en\":string,\"reply_ne\":string}}\n\
         Rules:\n\
         - Leave owner_name or site_name as null if the speaker did NOT mention them (do not invent placeholders).\n\
         - Understand Nepali Devanagari, Romanized Nepali (e.g. 'Group A lai Birtamod pathau', 'Prakash bahek'), and English.\n\
         - Never use em dashes.\n\
         - Keep replies short and clear for voice playback.",
        known_staff.join(", "),
        known_groups.join(", ")
    );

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
                { "role": "user", "content": format!("Auto-detected hint: {}\nTranscript: {}", detected_lang, req.transcript) }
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
                        if let Ok(mut intent) = serde_json::from_str::<ParsedVoiceIntent>(cleaned) {
                            if intent.detected_language != "ne" && intent.detected_language != "en" {
                                intent.detected_language = detected_lang.to_string();
                            }
                            recompute_missing_slots(&mut intent);
                            info!(model = %model, action = %intent.action, lang = %intent.detected_language, "Omniroute parsed voice command");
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
    let mut fallback = fallback_parse(&req.transcript, known_staff, known_groups);
    recompute_missing_slots(&mut fallback);
    VoiceParseOutcome {
        intent: fallback,
        model_used: "local-deterministic-fallback".to_string(),
    }
}

fn fallback_parse(
    transcript: &str,
    known_staff: &[String],
    known_groups: &[String],
) -> ParsedVoiceIntent {
    let lower = transcript.to_lowercase();
    let detected_language = detect_transcript_language(transcript).to_string();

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
            detected_language,
            group_name: matched_group.clone(),
            new_group_name: None,
            staff_names,
            exclude_names,
            owner_name: None,
            site_name: None,
            job_type: None,
            missing_slots: vec![],
            follow_up_question_en: None,
            follow_up_question_ne: None,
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
            detected_language,
            group_name: None,
            new_group_name: None,
            staff_names: vec![],
            exclude_names: vec![],
            owner_name: None,
            site_name: None,
            job_type: None,
            missing_slots: vec![],
            follow_up_question_en: None,
            follow_up_question_ne: None,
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
        let known_places = [
            "birtamod", "surunga", "damak", "kakarbhitta", "charpane", "dhulabari",
            "kanakai", "arjun", "bhadrapur", "बिर्तामोड", "सुरुङ्गा", "दमक", "काँकडभिट्टा",
        ];
        let site_name = known_places
            .iter()
            .find(|p| lower.contains(**p) || transcript.contains(**p))
            .map(|p| {
                let mut chars = p.chars();
                match chars.next() {
                    Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                    None => p.to_string(),
                }
            });

        return ParsedVoiceIntent {
            action: "dispatch".to_string(),
            detected_language,
            group_name: matched_group.clone(),
            new_group_name: None,
            staff_names,
            exclude_names,
            owner_name: None,
            site_name,
            job_type: Some("Field Fabrication".to_string()),
            missing_slots: vec![],
            follow_up_question_en: None,
            follow_up_question_ne: None,
            reply_en: format!(
                "Dispatched {} to field site with GPS.",
                matched_group.unwrap_or_else(|| "selected technicians".to_string())
            ),
            reply_ne: "छानिएको टोलीलाई जीपीएस सहित फिल्डमा पठाइयो।".to_string(),
        };
    }

    ParsedVoiceIntent {
        action: "unknown".to_string(),
        detected_language,
        group_name: matched_group,
        new_group_name: None,
        staff_names,
        exclude_names,
        owner_name: None,
        site_name: None,
        job_type: None,
        missing_slots: vec![],
        follow_up_question_en: None,
        follow_up_question_ne: None,
        reply_en: "Please say send Group A to a site, mark Group B returned, or ask who is on floor.".to_string(),
        reply_ne: "कृपया ग्रुप ए लाई फिल्ड पठाउनुहोस्, ग्रुप बी फर्कियो भन्नुहोस्, वा कति जना काममा छन् सोध्नुहोस्।".to_string(),
    }
}
