mod attendance_cron;
mod camera_service;
mod config;
mod detection_service;
mod vlm_service;
mod voice_service;
mod whatsapp_service;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, patch, post},
    Json, Router,
};
use camera_service::{
    capture_single_snapshot, discover_cameras, fetch_all_cameras, parse_polygons, CameraRecord,
};
use chrono::{DateTime, Utc};
use config::AppConfig;
use detection_service::{
    CameraDetectionConfig, CameraRole, DetectionEngine, DetectionEvent, DetectionThresholds, Point,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::{cors::CorsLayer, services::ServeDir};
use tracing::{info, warn};
use voice_service::{parse_voice_command, VoiceCommandRequest};

#[derive(Clone)]
struct AppState {
    pool: PgPool,
    http: Client,
    config: Arc<AppConfig>,
    detection_engine: Arc<DetectionEngine>,
}

#[derive(Debug, Deserialize)]
struct RenameGroupRequest {
    name: String,
    member_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct CreateGroupRequest {
    name: String,
    member_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct FieldDispatchRequest {
    group_id: Option<String>,
    group_name: Option<String>,
    staff_ids: Vec<String>,
    owner_name: String,
    site_name: String,
    job_type: String,
    latitude: Option<f64>,
    longitude: Option<f64>,
    gps_accuracy_m: Option<f64>,
    #[serde(default = "default_source")]
    source: String,
}

fn default_source() -> String {
    "manual".to_string()
}

#[derive(Debug, Deserialize)]
struct FieldReturnRequest {
    staff_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CreateCameraRequest {
    id: Option<String>,
    name: String,
    zone: Option<String>,
    rtsp_url: Option<String>,
    role: Option<String>,
    count_visitors: Option<bool>,
    dwell_threshold_secs: Option<i32>,
    include_polygons: Option<Vec<Vec<Point>>>,
    exclude_polygons: Option<Vec<Vec<Point>>>,
}

#[derive(Debug, Deserialize)]
struct UpdateCameraConfigRequest {
    name: Option<String>,
    zone: Option<String>,
    rtsp_url: Option<String>,
    role: Option<String>,
    count_visitors: Option<bool>,
    dwell_threshold_secs: Option<i32>,
    include_polygons: Option<Vec<Vec<Point>>>,
    exclude_polygons: Option<Vec<Vec<Point>>>,
}

#[derive(Debug, Serialize)]
struct StaffItem {
    id: String,
    name: String,
    role: String,
    status: String,
    camera_zone: Option<String>,
    current_site: Option<String>,
    current_owner: Option<String>,
    current_job: Option<String>,
    field_lat: Option<f64>,
    field_lng: Option<f64>,
    last_seen_local: String,
}

#[derive(Debug, Serialize)]
struct GroupItem {
    id: String,
    name: String,
    member_ids: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "workshop_sherlock=info,tower_http=info".into()),
        )
        .init();

    let config = Arc::new(AppConfig::from_env()?);
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&config.database_url)
        .await?;

    let http = Client::builder().build()?;

    let initial_thresholds = match load_admin_settings_map(&pool).await {
        Ok(settings) => extract_thresholds(&settings),
        Err(err) => {
            warn!(error = %err, "Using default detection thresholds on startup");
            DetectionThresholds::default()
        }
    };
    let detection_engine = Arc::new(DetectionEngine::new(initial_thresholds));

    // Start 24/7 background attendance dead-man switch + 6h disk/WAHA janitor
    attendance_cron::spawn_attendance_cron(pool.clone(), http.clone(), (*config).clone());

    let state = AppState {
        pool,
        http,
        config: config.clone(),
        detection_engine,
    };

    let app = Router::new()
        .route("/api/health", get(health_check))
        .route("/api/overview", get(get_overview))
        .route("/api/cameras", get(list_cameras).post(create_camera))
        .route("/api/cameras/discover", post(discover_cameras_handler))
        .route("/api/cameras/:id", delete(delete_camera))
        .route("/api/cameras/:id/config", patch(update_camera_config))
        .route("/api/cameras/:id/snapshot", post(capture_camera_snapshot))
        .route("/api/cameras/:id/toggle", post(toggle_camera))
        .route("/api/detections/ingest", post(ingest_detection))
        .route(
            "/api/admin/settings",
            get(get_admin_settings).patch(update_admin_settings),
        )
        .route("/api/groups", get(list_groups).post(create_group))
        .route("/api/groups/:id", patch(update_group)))
        .route("/api/field/dispatch", post(dispatch_field_crew))
        .route("/api/field/return", post(return_field_crew))
        .route("/api/work-history", get(get_work_history))
        .route("/api/voice/command", post(handle_voice_command))
        .nest_service("/", ServeDir::new("static"))
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    info!(%addr, "Workshop Sherlock backend listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health_check() -> impl IntoResponse {
    Json(json!({ "status": "ok", "service": "workshop-sherlock" }))
}

async fn get_overview(State(state): State<AppState>) -> Result<Json<Value>, (StatusCode, String)> {
    let staff_rows = sqlx::query(
        "SELECT id, name, role, status, camera_zone, current_site, current_owner, current_job, field_lat, field_lng, last_seen_at FROM public.staff ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_err)?;

    let staff: Vec<StaffItem> = staff_rows
        .into_iter()
        .map(|r| {
            let last_seen: DateTime<Utc> = r.get("last_seen_at");
            StaffItem {
                id: r.get("id"),
                name: r.get("name"),
                role: r.get("role"),
                status: r.get("status"),
                camera_zone: r.get("camera_zone"),
                current_site: r.get("current_site"),
                current_owner: r.get("current_owner"),
                current_job: r.get("current_job"),
                field_lat: r.get("field_lat"),
                field_lng: r.get("field_lng"),
                last_seen_local: state.config.format_local_time(last_seen),
            }
        })
        .collect();

    let groups = fetch_groups(&state.pool).await.map_err(internal_err)?;
    let cameras = fetch_all_cameras(&state.pool).await.map_err(internal_err)?;

    let online_cams = cameras.iter().filter(|c| c.online).count();
    let total_cams = cameras.len();
    let on_floor = staff.iter().filter(|s| s.status == "floor").count();
    let in_field = staff.iter().filter(|s| s.status == "field").count();

    Ok(Json(json!({
        "workshop": "Sarita Grill Udhyog",
        "server_time_local": state.config.format_local_datetime(Utc::now()),
        "metrics": {
            "online_cameras": online_cams,
            "total_cameras": total_cams,
            "on_floor": on_floor,
            "in_field": in_field,
            "total_staff": staff.len()
        },
        "staff": staff,
        "groups": groups,
        "cameras": cameras
    })))
}

fn validate_camera_role(role: &str) -> Result<&static str, (StatusCode, String)> {
    match role.trim().to_ascii_lowercase().as_str() {
        "front_apron" => Ok("front_apron"),
        "inside_bay" => Ok("inside_bay"),
        "rear_perimeter" => Ok("rear_perimeter"),
        _ => Err((
            StatusCode::BAD_REQUEST,
            "Invalid camera role. Expected front_apron, inside_bay, or rear_perimeter.".to_string(),
        )),
    }
}

async fn list_cameras(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let cameras = fetch_all_cameras(&state.pool).await.map_err(internal_err)?;
    let online_count = cameras.iter().filter(|c| c.online).count();
    let total_count = cameras.len();
    Ok(Json(json!({
        "cameras": cameras,
        "online_count": online_count,
        "total_count": total_count
    })))
}

async fn create_camera(
    State(state): State<AppState>,
    Json(payload): Json<CreateCameraRequest>,
) -> Result<Json<CameraRecord>, (StatusCode, String)> {
    let trimmed_name = payload.name.trim();
    if trimmed_name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Camera name cannot be empty.".to_string(),
        ));
    }

    let role_str = match payload.role.as_deref() {
        Some(r) => validate_camera_role(r)?,
        None => "front_apron",
    };

    let cam_id = payload
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("cam_{}", &uuid::Uuid::new_v4().to_string()[..8]));

    let zone = payload
        .zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Workshop Zone")
        .to_string();

    let rtsp_url = payload
        .rtsp_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let count_visitors = payload
        .count_visitors
        .unwrap_or(role_str != "rear_perimeter");
    let dwell_threshold_secs = payload
        .dwell_threshold_secs
        .unwrap_or(if role_str == "front_apron" { 15 } else { 0 })
        .max(0);

    let include_polygons = payload.include_polygons.unwrap_or_default();
    let exclude_polygons = payload.exclude_polygons.unwrap_or_default();

    let row = sqlx::query(
        r#"
        INSERT INTO public.camera_status (
            id, name, zone, rtsp_url, role, count_visitors, dwell_threshold_secs,
            include_polygons, exclude_polygons, online, auto_detected, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, TRUE, FALSE, NOW())
        RETURNING
            id, name, zone, rtsp_url, role, count_visitors, dwell_threshold_secs,
            include_polygons, exclude_polygons, online, auto_detected, last_heartbeat, last_snapshot_at
        "#,
    )
    .bind(&cam_id)
    .bind(trimmed_name)
    .bind(&zone)
    .bind(&rtsp_url)
    .bind(role_str)
    .bind(count_visitors)
    .bind(dwell_threshold_secs)
    .bind(serde_json::to_value(&include_polygons).unwrap_or_else(|_| json!([])))
    .bind(serde_json::to_value(&exclude_polygons).unwrap_or_else(|_| json!([])))
    .fetch_one(&state.pool)
    .await
    .map_err(internal_err)?;

    Ok(Json(CameraRecord {
        id: row.get("id"),
        name: row.get("name"),
        zone: row.get("zone"),
        rtsp_url: row.get("rtsp_url"),
        role: row.get("role"),
        count_visitors: row.get("count_visitors"),
        dwell_threshold_secs: row.get("dwell_threshold_secs"),
        include_polygons: parse_polygons(row.get("include_polygons")),
        exclude_polygons: parse_polygons(row.get("exclude_polygons")),
        online: row.get("online"),
        auto_detected: row.get("auto_detected"),
        last_heartbeat: row.get("last_heartbeat"),
        last_snapshot_at: row.get("last_snapshot_at"),
    }))
}

async fn discover_cameras_handler(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let result = discover_cameras(&state.pool, &state.config)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    Ok(Json(json!({
        "cameras": result.cameras,
        "online_count": result.online_count,
        "total_count": result.total_count,
        "probed_count": result.probed_count,
        "discovered_at_local": state.config.format_local_datetime(result.discovered_at)
    })))
}

async fn update_camera_config(
    State(state): State<AppState>,
    Path(cam_id): Path<String>,
    Json(payload): Json<UpdateCameraConfigRequest>,
) -> Result<Json<CameraRecord>, (StatusCode, String)> {
    let existing = sqlx::query(
        r#"
        SELECT
            id, name, zone, rtsp_url, role, count_visitors, dwell_threshold_secs,
            include_polygons, exclude_polygons, online, auto_detected, last_heartbeat, last_snapshot_at
        FROM public.camera_status
        WHERE id = $1
        "#,
    )
    .bind(&cam_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_err)?
    .ok_or((StatusCode::NOT_FOUND, "Camera not found".to_string()))?;

    let name = match payload.name {
        Some(ref n) if !n.trim().is_empty() => n.trim().to_string(),
        Some(_) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "Camera name cannot be empty.".to_string(),
            ))
        }
        None => existing.get("name"),
    };

    let zone = match payload.zone {
        Some(ref z) if !z.trim().is_empty() => z.trim().to_string(),
        _ => existing.get("zone"),
    };

    let rtsp_url = match payload.rtsp_url {
        Some(ref u) => {
            let trimmed = u.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => existing.get("rtsp_url"),
    };

    let role = match payload.role.as_deref() {
        Some(r) => validate_camera_role(r)?.to_string(),
        None => existing.get("role"),
    };

    let count_visitors = payload
        .count_visitors
        .unwrap_or_else(|| existing.get("count_visitors"));

    let dwell_threshold_secs = payload
        .dwell_threshold_secs
        .unwrap_or_else(|| existing.get("dwell_threshold_secs"))
        .max(0);

    let include_polygons = match payload.include_polygons {
        Some(polys) => serde_json::to_value(polys).unwrap_or_else(|_| json!([])),
        None => existing.get("include_polygons"),
    };

    let exclude_polygons = match payload.exclude_polygons {
        Some(polys) => serde_json::to_value(polys).unwrap_or_else(|_| json!([])),
        None => existing.get("exclude_polygons"),
    };

    let updated = sqlx::query(
        r#"
        UPDATE public.camera_status
        SET name = $1,
            zone = $2,
            rtsp_url = $3,
            role = $4,
            count_visitors = $5,
            dwell_threshold_secs = $6,
            include_polygons = $7,
            exclude_polygons = $8,
            updated_at = NOW()
        WHERE id = $9
        RETURNING
            id, name, zone, rtsp_url, role, count_visitors, dwell_threshold_secs,
            include_polygons, exclude_polygons, online, auto_detected, last_heartbeat, last_snapshot_at
        "#,
    )
    .bind(&name)
    .bind(&zone)
    .bind(&rtsp_url)
    .bind(&role)
    .bind(count_visitors)
    .bind(dwell_threshold_secs)
    .bind(&include_polygons)
    .bind(&exclude_polygons)
    .bind(&cam_id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal_err)?;

    Ok(Json(CameraRecord {
        id: updated.get("id"),
        name: updated.get("name"),
        zone: updated.get("zone"),
        rtsp_url: updated.get("rtsp_url"),
        role: updated.get("role"),
        count_visitors: updated.get("count_visitors"),
        dwell_threshold_secs: updated.get("dwell_threshold_secs"),
        include_polygons: parse_polygons(updated.get("include_polygons")),
        exclude_polygons: parse_polygons(updated.get("exclude_polygons")),
        online: updated.get("online"),
        auto_detected: updated.get("auto_detected"),
        last_heartbeat: updated.get("last_heartbeat"),
        last_snapshot_at: updated.get("last_snapshot_at"),
    }))
}

async fn delete_camera(
    State(state): State<AppState>,
    Path(cam_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let result = sqlx::query("DELETE FROM public.camera_status WHERE id = $1")
        .bind(&cam_id)
        .execute(&state.pool)
        .await
        .map_err(internal_err)?;

    if result.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "Camera not found".to_string()));
    }

    Ok(Json(json!({ "id": cam_id, "deleted": true })))
}

async fn capture_camera_snapshot(
    State(state): State<AppState>,
    Path(cam_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let row = sqlx::query("SELECT id, name, rtsp_url FROM public.camera_status WHERE id = $1")
        .bind(&cam_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal_err)?
        .ok_or((StatusCode::NOT_FOUND, "Camera not found".to_string()))?;

    let camera_name: String = row.get("name");
    let rtsp_url: Option<String> = row.get("rtsp_url");

    let snapshot = capture_single_snapshot(rtsp_url.as_deref(), &cam_id, &camera_name).await;

    let _ = sqlx::query(
        "UPDATE public.camera_status SET last_snapshot_at = NOW(), updated_at = NOW() WHERE id = $1",
    )
    .bind(&cam_id)
    .execute(&state.pool)
    .await;

    Ok(Json(json!({
        "camera_id": snapshot.camera_id,
        "camera_name": snapshot.camera_name,
        "data_url": snapshot.data_url,
        "source": snapshot.source,
        "captured_at": snapshot.captured_at,
        "captured_at_local": state.config.format_local_datetime(snapshot.captured_at),
        "message": snapshot.message
    })))
}

async fn ingest_detection(
    State(state): State<AppState>,
    Json(event): Json<DetectionEvent>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let cam_row = sqlx::query(
        r#"
        SELECT id, name, zone, role, count_visitors, dwell_threshold_secs, include_polygons, exclude_polygons
        FROM public.camera_status
        WHERE id = $1
        "#,
    )
    .bind(&event.camera_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_err)?
    .ok_or((StatusCode::NOT_FOUND, "Camera not found".to_string()))?;

    let camera_name: String = cam_row.get("name");
    let camera_zone: String = cam_row.get("zone");
    let role_str: String = cam_row.get("role");
    let role = CameraRole::from_str_lossy(&role_str);

    let cam_cfg = CameraDetectionConfig {
        camera_id: cam_row.get("id"),
        role,
        count_visitors: cam_row.get("count_visitors"),
        dwell_threshold_secs: cam_row.get::<i32, _>("dwell_threshold_secs") as i64,
        include_polygons: parse_polygons(cam_row.get("include_polygons")),
        exclude_polygons: parse_polygons(cam_row.get("exclude_polygons")),
    };

    let outcome = state.detection_engine.process_detection(&event, &cam_cfg);

    // 1. Staff attendance heartbeat
    if let Some(ref staff_id) = outcome.staff_heartbeat_id {
        let _ = sqlx::query(
            "UPDATE public.staff SET last_seen_at = NOW(), camera_zone = $1 WHERE id = $2",
        )
        .bind(&camera_zone)
        .bind(staff_id)
        .execute(&state.pool)
        .await;

        let _ = sqlx::query(
            "UPDATE public.attendance_logs SET last_seen_at = NOW() WHERE staff_id = $1 AND exit_time IS NULL",
        )
        .bind(staff_id)
        .execute(&state.pool)
        .await;
    }

    // 2. Confirmed walk-in visitor volume increment
    if outcome.counted_as_visitor {
        let (recorded_date, hour_of_day) = state.config.local_date_and_hour(event.timestamp);
        if let Err(err) = sqlx::query(
            r#"
            INSERT INTO public.hourly_visitor_volume (recorded_date, hour_of_day, walkin_visitors)
            VALUES ($1, $2, 1)
            ON CONFLICT (recorded_date, hour_of_day)
            DO UPDATE SET walkin_visitors = public.hourly_visitor_volume.walkin_visitors + 1
            "#,
        )
        .bind(recorded_date)
        .bind(hour_of_day)
        .execute(&state.pool)
        .await
        {
            warn!(error = %err, "Failed incrementing hourly_visitor_volume");
        }
    }

    // 3. Rear perimeter security alert logging + optional WhatsApp dispatch
    if outcome.trigger_rear_security_alert {
        let person_label = event
            .person_label
            .clone()
            .unwrap_or_else(|| "Unknown Person".to_string());
        let summary = format!(
            "Rear perimeter alert on {} ({}): unknown person detected inside monitored boundary.",
            camera_name, camera_zone
        );

        if let Err(err) = sqlx::query(
            r#"
            INSERT INTO public.surveillance_events (camera_id, event_type, person_label, ai_summary)
            VALUES ($1, 'rear_perimeter_alert', $2, $3)
            "#,
        )
        .bind(&event.camera_id)
        .bind(&person_label)
        .bind(&summary)
        .execute(&state.pool)
        .await
        {
            warn!(error = %err, "Failed inserting rear_perimeter_alert into surveillance_events");
        }

        let whatsapp_enabled = load_admin_settings_map(&state.pool)
            .await
            .ok()
            .and_then(|m| m.get("whatsapp_rear_alerts").and_then(Value::as_bool))
            .unwrap_or(true);

        if whatsapp_enabled {
            if let Some(chat_id) = state.config.owner_whatsapp_chat_id.clone() {
                let http = state.http.clone();
                let waha_url = state.config.waha_url.clone();
                let waha_session = state.config.waha_session.clone();
                let waha_api_key = state.config.waha_api_key.clone();
                let local_time = state.config.format_local_datetime(event.timestamp);
                let msg = format!(
                    "Workshop Sherlock Alert: {} at {} ({}).",
                    summary, local_time, event.camera_id
                );

                tokio::spawn(async move {
                    if let Err(err) = whatsapp_service::send_whatsapp_text(
                        &http,
                        &waha_url,
                        &waha_session,
                        waha_api_key.as_deref(),
                        &chat_id,
                        &msg,
                    )
                    .await
                    {
                        warn!(error = %err, "Failed sending rear perimeter WhatsApp alert");
                    }
                });
            }
        }
    }

    Ok(Json(json!({
        "camera_id": event.camera_id,
        "camera_role": role.as_str(),
        "outcome": outcome,
        "processed_at_local": state.config.format_local_datetime(Utc::now())
    })))
}

async fn get_admin_settings(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let settings = load_admin_settings_map(&state.pool)
        .await
        .map_err(internal_err)?;
    Ok(Json(json!({ "settings": Value::Object(settings) })))
}

async fn update_admin_settings(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let updates = match payload.get("settings").and_then(Value::as_object) {
        Some(obj) => obj,
        None => payload.as_object().ok_or((
            StatusCode::BAD_REQUEST,
            "Settings payload must be a JSON object.".to_string(),
        ))?,
    };

    for (key, value) in updates {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            continue;
        }
        sqlx::query(
            r#"
            INSERT INTO public.admin_settings (key, value, updated_at)
            VALUES ($1, $2, NOW())
            ON CONFLICT (key) DO UPDATE SET
                value = EXCLUDED.value,
                updated_at = NOW()
            "#,
        )
        .bind(trimmed)
        .bind(value)
        .execute(&state.pool)
        .await
        .map_err(internal_err)?;
    }

    let settings = load_admin_settings_map(&state.pool)
        .await
        .map_err(internal_err)?;
    let thresholds = extract_thresholds(&settings);
    state.detection_engine.update_thresholds(thresholds);

    Ok(Json(json!({
        "settings": Value::Object(settings),
        "updated": true
    })))
}

async fn load_admin_settings_map(pool: &PgPool) -> Result<Map<String, Value>, sqlx::Error> {
    let rows = sqlx::query("SELECT key, value FROM public.admin_settings ORDER BY key")
        .fetch_all(pool)
        .await?;

    let mut map = Map::new();
    for row in rows {
        let key: String = row.get("key");
        let value: Value = row.get("value");
        map.insert(key, value);
    }
    Ok(map)
}

fn extract_thresholds(settings: &Map<String, Value>) -> DetectionThresholds {
    let defaults = DetectionThresholds::default();
    let dedup_cooldown_mins = settings
        .get("dedup_cooldown_mins")
        .and_then(Value::as_i64)
        .unwrap_or(defaults.dedup_cooldown_mins)
        .max(1);
    let cross_cam_handoff_secs = settings
        .get("cross_cam_handoff_secs")
        .and_then(Value::as_i64)
        .unwrap_or(defaults.cross_cam_handoff_secs)
        .max(0);
    let staff_interaction_secs = settings
        .get("staff_interaction_secs")
        .and_then(Value::as_i64)
        .unwrap_or(defaults.staff_interaction_secs)
        .max(0);

    DetectionThresholds {
        dedup_cooldown_mins,
        cross_cam_handoff_secs,
        staff_interaction_secs,
    }
}

async fn toggle_camera(
    State(state): State<AppState>,
    Path(cam_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let row = sqlx::query(
        "UPDATE public.camera_status SET online = NOT online, last_heartbeat = NOW(), updated_at = NOW() WHERE id = $1 RETURNING id, online",
    )
    .bind(&cam_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal_err)?
    .ok_or((StatusCode::NOT_FOUND, "Camera not found".to_string()))?;

    Ok(Json(json!({
        "id": row.get::<String, _>("id"),
        "online": row.get::<bool, _>("online")
    })))
}

async fn list_groups(
    State(state): State<AppState>,
) -> Result<Json<Vec<GroupItem>>, (StatusCode, String)> {
    let groups = fetch_groups(&state.pool).await.map_err(internal_err)?;
    Ok(Json(groups))
}

async fn create_group(
    State(state): State<AppState>,
    Json(payload): Json<CreateGroupRequest>,
) -> Result<Json<GroupItem>, (StatusCode, String)> {
    let trimmed = payload.name.trim();
    if trimmed.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Group name cannot be empty".to_string(),
        ));
    }
    let id = format!("g_{}", &uuid::Uuid::new_v4().to_string()[..8]);

    sqlx::query("INSERT INTO public.worker_groups (id, name) VALUES ($1, $2)")
        .bind(&id)
        .bind(trimmed)
        .execute(&state.pool)
        .await
        .map_err(internal_err)?;

    for sid in &payload.member_ids {
        let _ = sqlx::query(
            "INSERT INTO public.worker_group_members (group_id, staff_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(sid)
        .execute(&state.pool)
        .await;
    }

    Ok(Json(GroupItem {
        id,
        name: trimmed.to_string(),
        member_ids: payload.member_ids,
    }))
}

async fn update_group(
    State(state): State<AppState>,
    Path(group_id): Path<String>,
    Json(payload): Json<RenameGroupRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let trimmed = payload.name.trim();
    if trimmed.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Group name cannot be empty".to_string(),
        ));
    }

    sqlx::query("UPDATE public.worker_groups SET name = $1, updated_at = NOW() WHERE id = $2")
        .bind(trimmed)
        .bind(&group_id)
        .execute(&state.pool)
        .await
        .map_err(internal_err)?;

    if let Some(members) = payload.member_ids {
        sqlx::query("DELETE FROM public.worker_group_members WHERE group_id = $1")
            .bind(&group_id)
            .execute(&state.pool)
            .await
            .map_err(internal_err)?;

        for sid in members {
            let _ = sqlx::query(
                "INSERT INTO public.worker_group_members (group_id, staff_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(&group_id)
            .bind(sid)
            .execute(&state.pool)
            .await;
        }
    }

    Ok(Json(
        json!({ "id": group_id, "name": trimmed, "updated": true }),
    ))
}

async fn dispatch_field_crew(
    State(state): State<AppState>,
    Json(payload): Json<FieldDispatchRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if payload.staff_ids.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Select at least one technician".to_string(),
        ));
    }

    let names_rows = sqlx::query("SELECT id, name FROM public.staff WHERE id = ANY($1)")
        .bind(&payload.staff_ids)
        .fetch_all(&state.pool)
        .await
        .map_err(internal_err)?;

    let staff_names: Vec<String> = names_rows.into_iter().map(|r| r.get("name")).collect();

    sqlx::query(
        r#"
        UPDATE public.staff
        SET status = 'field',
            current_site = $1,
            current_owner = $2,
            current_job = $3,
            field_lat = $4,
            field_lng = $5,
            field_started_at = NOW(),
            last_seen_at = NOW()
        WHERE id = ANY($6)
        "#,
    )
    .bind(&payload.site_name)
    .bind(&payload.owner_name)
    .bind(&payload.job_type)
    .bind(payload.latitude)
    .bind(payload.longitude)
    .bind(&payload.staff_ids)
    .execute(&state.pool)
    .await
    .map_err(internal_err)?;

    // Pause CCTV auto-checkout for dispatched field staff
    sqlx::query(
        "UPDATE public.attendance_logs SET field_override = TRUE, last_seen_at = NOW() WHERE staff_id = ANY($1) AND exit_time IS NULL",
    )
    .bind(&payload.staff_ids)
    .execute(&state.pool)
    .await
    .map_err(internal_err)?;

    let source = match payload.source.as_str() {
        "voice" | "whatsapp" => payload.source.as_str(),
        _ => "manual",
    };

    let row = sqlx::query(
        r#"
        INSERT INTO public.field_work_history
            (group_id, group_name, staff_ids, staff_names, owner_name, site_name, job_type, latitude, longitude, gps_accuracy_m, source)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
        RETURNING id, dispatched_at
        "#,
    )
    .bind(&payload.group_id)
    .bind(&payload.group_name)
    .bind(&payload.staff_ids)
    .bind(&staff_names)
    .bind(&payload.owner_name)
    .bind(&payload.site_name)
    .bind(&payload.job_type)
    .bind(payload.latitude)
    .bind(payload.longitude)
    .bind(payload.gps_accuracy_m)
    .bind(source)
    .fetch_one(&state.pool)
    .await
    .map_err(internal_err)?;

    let dispatched_at: DateTime<Utc> = row.get("dispatched_at");

    Ok(Json(json!({
        "id": row.get::<uuid::Uuid, _>("id"),
        "dispatched_at_local": state.config.format_local_datetime(dispatched_at),
        "staff_names": staff_names,
        "status": "active"
    })))
}

async fn return_field_crew(
    State(state): State<AppState>,
    Json(payload): Json<FieldReturnRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if payload.staff_ids.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Provide at least one staff_id".to_string(),
        ));
    }

    sqlx::query(
        r#"
        UPDATE public.staff
        SET status = 'floor',
            current_site = NULL,
            current_owner = NULL,
            current_job = NULL,
            field_lat = NULL,
            field_lng = NULL,
            field_started_at = NULL,
            last_seen_at = NOW()
        WHERE id = ANY($1)
        "#,
    )
    .bind(&payload.staff_ids)
    .execute(&state.pool)
    .await
    .map_err(internal_err)?;

    sqlx::query(
        "UPDATE public.attendance_logs SET field_override = FALSE, last_seen_at = NOW() WHERE staff_id = ANY($1) AND exit_time IS NULL",
    )
    .bind(&payload.staff_ids)
    .execute(&state.pool)
    .await
    .map_err(internal_err)?;

    sqlx::query(
        "UPDATE public.field_work_history SET status = 'completed', returned_at = NOW() WHERE status = 'active' AND staff_ids && $1",
    )
    .bind(&payload.staff_ids)
    .execute(&state.pool)
    .await
    .map_err(internal_err)?;

    Ok(Json(json!({
        "returned": true,
        "returned_at_local": state.config.format_local_time(Utc::now())
    })))
}

async fn get_work_history(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let rows = sqlx::query(
        r#"
        SELECT id, group_name, staff_names, owner_name, site_name, job_type, latitude, longitude, source, status, dispatched_at, returned_at
        FROM public.field_work_history
        ORDER BY dispatched_at DESC
        LIMIT 50
        "#,
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal_err)?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let dispatched_at: DateTime<Utc> = r.get("dispatched_at");
            let returned_at: Option<DateTime<Utc>> = r.get("returned_at");
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "group_name": r.get::<Option<String>, _>("group_name"),
                "staff_names": r.get::<Vec<String>, _>("staff_names"),
                "owner_name": r.get::<String, _>("owner_name"),
                "site_name": r.get::<String, _>("site_name"),
                "job_type": r.get::<String, _>("job_type"),
                "latitude": r.get::<Option<f64>, _>("latitude"),
                "longitude": r.get::<Option<f64>, _>("longitude"),
                "source": r.get::<String, _>("source"),
                "status": r.get::<String, _>("status"),
                "dispatched_at_local": state.config.format_local_datetime(dispatched_at),
                "returned_at_local": returned_at.map(|dt| state.config.format_local_time(dt))
            })
        })
        .collect();

    Ok(Json(json!({ "history": items })))
}

async fn handle_voice_command(
    State(state): State<AppState>,
    Json(req): Json<VoiceCommandRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let staff_rows = sqlx::query("SELECT id, name FROM public.staff ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .map_err(internal_err)?;
    let staff_pairs: Vec<(String, String)> = staff_rows
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();
    let known_staff: Vec<String> = staff_pairs.iter().map(|(_, n)| n.clone()).collect();

    let groups = fetch_groups(&state.pool).await.map_err(internal_err)?;
    let known_groups: Vec<String> = groups.iter().map(|g| g.name.clone()).collect();

    let outcome =
        parse_voice_command(&state.http, &state.config, &req, &known_staff, &known_groups).await;
    let intent = outcome.intent;
    let detected_lang = intent.detected_language.clone();
    let is_nepali = detected_lang.starts_with("ne");

    // Resolve target staff IDs from group_name and/or staff_names minus exclude_names
    let mut target_ids: Vec<String> = Vec::new();
    let mut matched_group_id: Option<String> = None;
    let mut matched_group_name: Option<String> = None;

    if let Some(ref gname) = intent.group_name {
        if let Some(g) = groups.iter().find(|g| {
            g.name.eq_ignore_ascii_case(gname)
                || g.name.to_lowercase().contains(&gname.to_lowercase())
        }) {
            matched_group_id = Some(g.id.clone());
            matched_group_name = Some(g.name.clone());
            target_ids.extend(g.member_ids.clone());
        }
    }

    for sname in &intent.staff_names {
        let low = sname.to_lowercase();
        if let Some((id, _)) = staff_pairs
            .iter()
            .find(|(_, n)| n.to_lowercase().contains(&low))
        {
            if !target_ids.contains(id) {
                target_ids.push(id.clone());
            }
        }
    }

    if !intent.exclude_names.is_empty() {
        let excl: Vec<String> = intent
            .exclude_names
            .iter()
            .map(|e| e.to_lowercase())
            .collect();
        target_ids.retain(|id| {
            let name = staff_pairs
                .iter()
                .find(|(sid, _)| sid == id)
                .map(|(_, n)| n.to_lowercase())
                .unwrap_or_default();
            !excl.iter().any(|ex| name.contains(ex))
        });
    }

    // If talk-back mode is enabled and dispatch is missing owner or site, ask follow-up question first
    if req.talk_back_mode
        && intent.action == "dispatch"
        && !target_ids.is_empty()
        && !intent.missing_slots.is_empty()
    {
        let awaiting_slot = intent.missing_slots[0].clone();
        let follow_up_question = if is_nepali {
            intent
                .follow_up_question_ne
                .clone()
                .unwrap_or_else(|| "कृपया थप विवरण भन्नुहोस्।".to_string())
        } else {
            intent
                .follow_up_question_en
                .clone()
                .unwrap_or_else(|| "Please provide the missing job detail.".to_string())
        };

        if let Err(e) = sqlx::query(
            r#"
            INSERT INTO public.voice_command_logs (transcript, language, parsed_intent, model_used, executed, reply_text)
            VALUES ($1, $2, $3, $4, FALSE, $5)
            "#,
        )
        .bind(&req.transcript)
        .bind(&detected_lang)
        .bind(serde_json::to_value(&intent).unwrap_or_else(|_| json!({})))
        .bind(&outcome.model_used)
        .bind(&follow_up_question)
        .execute(&state.pool)
        .await
        {
            warn!(error = %e, "Failed logging voice follow-up turn to Supabase");
        }

        return Ok(Json(json!({
            "executed": false,
            "needs_follow_up": true,
            "awaiting_slot": awaiting_slot,
            "follow_up_question": follow_up_question,
            "detected_language": detected_lang,
            "model_used": outcome.model_used,
            "intent": intent,
            "reply_text": follow_up_question
        })));
    }

    let mut executed = false;

    match intent.action.as_str() {
        "dispatch" if !target_ids.is_empty() => {
            let dispatch_req = FieldDispatchRequest {
                group_id: matched_group_id,
                group_name: matched_group_name,
                staff_ids: target_ids,
                owner_name: intent
                    .owner_name
                    .clone()
                    .unwrap_or_else(|| "Walk-in Client".to_string()),
                site_name: intent
                    .site_name
                    .clone()
                    .unwrap_or_else(|| "Phone GPS Site".to_string()),
                job_type: intent
                    .job_type
                    .clone()
                    .unwrap_or_else(|| "Field Fabrication".to_string()),
                latitude: req.latitude,
                longitude: req.longitude,
                gps_accuracy_m: req.gps_accuracy_m,
                source: "voice".to_string(),
            };
            if dispatch_field_crew(State(state.clone()), Json(dispatch_req))
                .await
                .is_ok()
            {
                executed = true;
            }
        }
        "return" if !target_ids.is_empty() => {
            if return_field_crew(
                State(state.clone()),
                Json(FieldReturnRequest {
                    staff_ids: target_ids,
                }),
            )
            .await
            .is_ok()
            {
                executed = true;
            }
        }
        "rename_group" => {
            if let (Some(gid), Some(new_name)) = (matched_group_id, intent.new_group_name.clone()) {
                if update_group(
                    State(state.clone()),
                    Path(gid),
                    Json(RenameGroupRequest {
                        name: new_name,
                        member_ids: None,
                    }),
                )
                .await
                .is_ok()
                {
                    executed = true;
                }
            }
        }
        "status_summary" => {
            executed = true;
        }
        _ => {}
    }

    let reply_text = if is_nepali {
        intent.reply_ne.clone()
    } else {
        intent.reply_en.clone()
    };

    if let Err(e) = sqlx::query(
        r#"
        INSERT INTO public.voice_command_logs (transcript, language, parsed_intent, model_used, executed, reply_text)
        VALUES ($1, $2, $3, $4, $5, $6)
        "#,
    )
    .bind(&req.transcript)
    .bind(&detected_lang)
    .bind(serde_json::to_value(&intent).unwrap_or_else(|_| json!({})))
    .bind(&outcome.model_used)
    .bind(executed)
    .bind(&reply_text)
    .execute(&state.pool)
    .await
    {
        warn!(error = %e, "Failed logging voice command to Supabase");
    }

    Ok(Json(json!({
        "executed": executed,
        "needs_follow_up": false,
        "awaiting_slot": Value::Null,
        "follow_up_question": Value::Null,
        "detected_language": detected_lang,
        "model_used": outcome.model_used,
        "intent": intent,
        "reply_text": reply_text
    })))
}

async fn fetch_groups(pool: &PgPool) -> Result<Vec<GroupItem>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT g.id, g.name, COALESCE(array_agg(m.staff_id) FILTER (WHERE m.staff_id IS NOT NULL), '{}') AS members
        FROM public.worker_groups g
        LEFT JOIN public.worker_group_members m ON m.group_id = g.id
        GROUP BY g.id, g.name
        ORDER BY g.id
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| GroupItem {
            id: r.get("id"),
            name: r.get("name"),
            member_ids: r.get("members"),
        })
        .collect())
}

fn internal_err<E: std::fmt::Display>(err: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}
