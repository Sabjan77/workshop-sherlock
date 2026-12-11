use crate::config::AppConfig;
use crate::whatsapp_service::{check_or_heal_waha_session, send_whatsapp_text};
use chrono::{DateTime, Utc};
use reqwest::Client;
use sqlx::{PgPool, Row};
use std::path::Path;
use std::time::Duration;
use tokio::fs;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{error, info, warn};

const TICK_INTERVAL: Duration = Duration::from_secs(60);
const MAINTENANCE_EVERY_TICKS: u64 = 360; // 6 hours

pub fn spawn_attendance_cron(pool: PgPool, client: Client, config: AppConfig) {
    tokio::spawn(async move {
        let mut ticker = interval(TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut tick_count: u64 = 0;

        loop {
            ticker.tick().await;
            tick_count = tick_count.wrapping_add(1);

            if let Err(err) = close_stale_shifts(&pool, &client, &config).await {
                error!(error = %err, "Attendance dead-man switch pass failed");
            }

            if tick_count % MAINTENANCE_EVERY_TICKS == 0 {
                run_maintenance_pass(&pool, &client, &config).await;
            }
        }
    });
}

/// Closes open CCTV shifts where staff have not been seen for >= staff_absence_timeout_minutes
/// AND are NOT marked on field override.
async fn close_stale_shifts(
    pool: &PgPool,
    client: &Client,
    config: &AppConfig,
) -> Result<(), String> {
    let rows = sqlx::query(
        r#"
        UPDATE public.attendance_logs a
        SET exit_time = a.last_seen_at
        FROM public.staff s
        WHERE a.staff_id = s.id
          AND a.exit_time IS NULL
          AND a.field_override = FALSE
          AND s.status <> 'field'
          AND NOW() - a.last_seen_at >= make_interval(mins => $1::int)
        RETURNING s.name AS staff_name, a.last_seen_at
        "#,
    )
    .bind(config.staff_absence_timeout_minutes as i32)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("DB error closing stale shifts: {}", e))?;

    for row in rows {
        let staff_name: String = row.get("staff_name");
        let last_seen: DateTime<Utc> = row.get("last_seen_at");
        let local_exit = config.format_local_time(last_seen);
        info!(staff = %staff_name, exit_time = %local_exit, "Auto-closed stale shift");

        if let Some(chat_id) = config.owner_whatsapp_chat_id.as_deref() {
            let msg = format!(
                "Workshop Sherlock: {} shift auto-closed at {} (no camera sighting for {} mins).",
                staff_name, local_exit, config.staff_absence_timeout_minutes
            );
            if let Err(e) = send_whatsapp_text(
                client,
                &config.waha_url,
                &config.waha_session,
                config.waha_api_key.as_deref(),
                chat_id,
                &msg,
            )
            .await
            {
                warn!(error = %e, "Failed to send WhatsApp shift-close alert");
            }
        }
    }

    Ok(())
}

async fn run_maintenance_pass(pool: &PgPool, client: &Client, config: &AppConfig) {
    info!("Running 6-hour Workshop Sherlock maintenance & self-healing pass");

    // 1. Prune old surveillance events
    if let Err(e) = sqlx::query(
        "DELETE FROM public.surveillance_events WHERE created_at < NOW() - make_interval(days => $1::int)",
    )
    .bind(config.event_retention_days as i32)
    .execute(pool)
    .await
    {
        warn!(error = %e, "Failed pruning old surveillance_events");
    }

    // 2. Prune expired unknown face rows and delete files from disk
    if let Ok(expired) = sqlx::query(
        "DELETE FROM public.pending_unknown_faces WHERE created_at < NOW() - make_interval(days => $1::int) RETURNING image_path",
    )
    .bind(config.pending_retention_days as i32)
    .fetch_all(pool)
    .await
    {
        for row in expired {
            let path: String = row.get("image_path");
            let _ = fs::remove_file(&path).await;
        }
    }

    // 3. Enforce bounded unknown_faces_dir file cap
    if let Err(e) = enforce_unknown_face_cap(&config.unknown_faces_dir, config.max_unknown_face_files).await {
        warn!(error = %e, "Failed enforcing unknown_faces_dir file cap");
    }

    // 4. Heal WAHA WhatsApp session if STOPPED or FAILED
    if let Err(e) = check_or_heal_waha_session(
        client,
        &config.waha_url,
        &config.waha_session,
        config.waha_api_key.as_deref(),
    )
    .await
    {
        warn!(error = %e, "WAHA self-heal check failed");
    }
}

async fn enforce_unknown_face_cap(dir: &str, max_files: usize) -> Result<(), String> {
    let dir_path = Path::new(dir);
    if !dir_path.exists() {
        return Ok(());
    }

    let mut entries = fs::read_dir(dir_path)
        .await
        .map_err(|e| format!("read_dir failed: {}", e))?;

    let mut files = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("next_entry failed: {}", e))?
    {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("jpg") {
            let modified = entry
                .metadata()
                .await
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            files.push((modified, path));
        }
    }

    if files.len() > max_files {
        files.sort_by_key(|(mtime, _)| *mtime);
        let to_delete = files.len() - max_files;
        for (_, path) in files.into_iter().take(to_delete) {
            let _ = fs::remove_file(path).await;
        }
    }

    Ok(())
}
