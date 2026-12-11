mod attendance_cron;
mod config;
mod vlm_service;
mod voice_service;
mod whatsapp_service;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use config::AppConfig;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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

#[derive(Debug, Serialize)]
struct CameraItem {
    id: String,
    name: String,
    zone: String,
    online: bool,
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

    // Start 24/7 background attendance dead-man switch + 6h disk/WAHA janitor
    attendance_cron::spawn_attendance_cron(pool.clone(), http.clone(), (*config).clone());

    let state = AppState {
        pool,
        http,
        config: config.clone(),
    };

    let app = Router::new()
        .route("/api/health", get(health_check))
        .route("/api/overview", get(get_overview))
        .route("/api/cameras/:id/toggle", post(toggle_camera))
        .route("/api/groups", get(list_groups).post(create_group))
        .route("/api/groups/:id", patch(update_group))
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

    let cam_rows = sqlx::query("SELECT id, name, zone, online FROM public.camera_status ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .map_err(internal_err)?;

    let cameras: Vec<CameraItem> = cam_rows
        .into_iter()
        .map(|r| CameraItem {
            id: r.get("id"),
            name: r.get("name"),
            zone: r.get("zone"),
            online: r.get("online"),
        })
        .collect();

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

async fn toggle_camera(
    State(state): State<AppState>,
    Path(cam_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let row = sqlx::query(
        "UPDATE public.camera_status SET online = NOT online, last_heartbeat = NOW() WHERE id = $1 RETURNING id, online",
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

async fn list_groups(State(state): State<AppState>) -> Result<Json<Vec<GroupItem>>, (StatusCode, String)> {
    let groups = fetch_groups(&state.pool).await.map_err(internal_err)?;
    Ok(Json(groups))
}

async fn create_group(
    State(state): State<AppState>,
    Json(payload): Json<CreateGroupRequest>,
) -> Result<Json<GroupItem>, (StatusCode, String)> {
    let trimmed = payload.name.trim();
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Group name cannot be empty".to_string()));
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
        return Err((StatusCode::BAD_REQUEST, "Group name cannot be empty".to_string()));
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

    Ok(Json(json!({ "id": group_id, "name": trimmed, "updated": true })))
}

async fn dispatch_field_crew(
    State(state): State<AppState>,
    Json(payload): Json<FieldDispatchRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if payload.staff_ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Select at least one technician".to_string()));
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
        return Err((StatusCode::BAD_REQUEST, "Provide at least one staff_id".to_string()));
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

async fn get_work_history(State(state): State<AppState>) -> Result<Json<Value>, (StatusCode, String)> {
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

    let outcome = parse_voice_command(&state.http, &state.config, &req, &known_staff, &known_groups).await;
    let intent = outcome.intent;
    let detected_lang = intent.detected_language.clone();
    let is_nepali = detected_lang.starts_with("ne");

    // Resolve target staff IDs from group_name and/or staff_names minus exclude_names
    let mut target_ids: Vec<String> = Vec::new();
    let mut matched_group_id: Option<String> = None;
    let mut matched_group_name: Option<String> = None;

    if let Some(ref gname) = intent.group_name {
        if let Some(g) = groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(gname) || g.name.to_lowercase().contains(&gname.to_lowercase()))
        {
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
        let excl: Vec<String> = intent.exclude_names.iter().map(|e| e.to_lowercase()).collect();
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
