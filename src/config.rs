use chrono::{DateTime, FixedOffset, NaiveDate, Timelike, Utc};
use std::env;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub database_url: String,
    pub omniroute_base_url: String,
    pub omniroute_api_key: String,
    pub omniroute_models: Vec<String>,
    pub waha_url: String,
    pub waha_session: String,
    pub waha_api_key: Option<String>,
    pub owner_whatsapp_chat_id: Option<String>,
    pub camera_rtsp_urls: Vec<String>,
    pub staff_absence_timeout_minutes: i64,
    pub event_retention_days: i64,
    pub pending_retention_days: i64,
    pub max_unknown_face_files: usize,
    pub unknown_faces_dir: String,
    pub timezone_offset_minutes: i32,
}

impl AppConfig {
    pub fn from_env() -> Result<Self, String> {
        let database_url = env::var("DATABASE_URL")
            .map_err(|_| "DATABASE_URL must be set (Supabase Postgres connection URI)".to_string())?;

        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8080);

        let omniroute_base_url = env::var("OMNIROUTE_BASE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:20128/v1".to_string())
            .trim_end_matches('/')
            .to_string();

        let omniroute_api_key = env::var("OMNIROUTE_API_KEY").unwrap_or_default();

        let omniroute_models = env::var("OMNIROUTE_MODELS")
            .unwrap_or_else(|_| "gemini-2.5-flash,qwen-2.5-vl-72b,llama-3.3-70b".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let waha_url = env::var("WAHA_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:3000".to_string())
            .trim_end_matches('/')
            .to_string();

        let waha_session = env::var("WAHA_SESSION").unwrap_or_else(|_| "default".to_string());
        let waha_api_key = env::var("WAHA_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let owner_whatsapp_chat_id = env::var("OWNER_WHATSAPP_CHAT_ID")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let camera_rtsp_urls = env::var("CAMERA_RTSP_URLS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let staff_absence_timeout_minutes = env::var("STAFF_ABSENCE_TIMEOUT_MINUTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);

        let event_retention_days = env::var("EVENT_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);

        let pending_retention_days = env::var("PENDING_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7);

        let max_unknown_face_files = env::var("MAX_UNKNOWN_FACE_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500);

        let unknown_faces_dir = env::var("UNKNOWN_FACES_DIR")
            .unwrap_or_else(|_| "/var/lib/workshop-sherlock/unknown_faces".to_string());

        // Nepal Standard Time: UTC+05:45 = +345 minutes
        let timezone_offset_minutes = env::var("TIMEZONE_OFFSET_MINUTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(345);

        Ok(Self {
            port,
            database_url,
            omniroute_base_url,
            omniroute_api_key,
            omniroute_models,
            waha_url,
            waha_session,
            waha_api_key,
            owner_whatsapp_chat_id,
            camera_rtsp_urls,
            staff_absence_timeout_minutes,
            event_retention_days,
            pending_retention_days,
            max_unknown_face_files,
            unknown_faces_dir,
            timezone_offset_minutes,
        })
    }

    fn local_offset(&self) -> FixedOffset {
        FixedOffset::east_opt(self.timezone_offset_minutes * 60)
            .unwrap_or_else(|| FixedOffset::east_opt(345 * 60).expect("valid offset"))
    }

    pub fn format_local_time(&self, utc_dt: DateTime<Utc>) -> String {
        utc_dt
            .with_timezone(&self.local_offset())
            .format("%I:%M %p")
            .to_string()
    }

    pub fn format_local_datetime(&self, utc_dt: DateTime<Utc>) -> String {
        utc_dt
            .with_timezone(&self.local_offset())
            .format("%d %b %Y, %I:%M %p")
            .to_string()
    }

    pub fn local_date_and_hour(&self, utc_dt: DateTime<Utc>) -> (NaiveDate, i16) {
        let local = utc_dt.with_timezone(&self.local_offset());
        (local.date_naive(), local.hour() as i16)
    }
}
