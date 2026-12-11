use crate::config::AppConfig;
use crate::detection_service::Point;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::{info, warn};

const TCP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const FFMPEG_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraRecord {
    pub id: String,
    pub name: String,
    pub zone: String,
    pub rtsp_url: Option<String>,
    pub role: String,
    pub count_visitors: bool,
    pub dwell_threshold_secs: i32,
    pub include_polygons: Vec<Vec<Point>>,
    pub exclude_polygons: Vec<Vec<Point>>,
    pub online: bool,
    pub auto_detected: bool,
    pub last_heartbeat: DateTime<Utc>,
    pub last_snapshot_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoverCamerasResult {
    pub cameras: Vec<CameraRecord>,
    pub online_count: usize,
    pub total_count: usize,
    pub probed_count: usize,
    pub discovered_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotResult {
    pub camera_id: String,
    pub camera_name: String,
    pub data_url: String,
    pub source: String,
    pub captured_at: DateTime<Utc>,
    pub message: String,
}

pub fn parse_polygons(val: Value) -> Vec<Vec<Point>> {
    serde_json::from_value(val).unwrap_or_default()
}

pub async fn fetch_all_cameras(pool: &PgPool) -> Result<Vec<CameraRecord>, sqlx::Error> {
    let rows = sqlx::query(
        r#"
        SELECT
            id,
            name,
            zone,
            rtsp_url,
            role,
            count_visitors,
            dwell_threshold_secs,
            include_polygons,
            exclude_polygons,
            online,
            auto_detected,
            last_heartbeat,
            last_snapshot_at
        FROM public.camera_status
        ORDER BY id
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| CameraRecord {
            id: r.get("id"),
            name: r.get("name"),
            zone: r.get("zone"),
            rtsp_url: r.get("rtsp_url"),
            role: r.get("role"),
            count_visitors: r.get("count_visitors"),
            dwell_threshold_secs: r.get("dwell_threshold_secs"),
            include_polygons: parse_polygons(r.get("include_polygons")),
            exclude_polygons: parse_polygons(r.get("exclude_polygons")),
            online: r.get("online"),
            auto_detected: r.get("auto_detected"),
            last_heartbeat: r.get("last_heartbeat"),
            last_snapshot_at: r.get("last_snapshot_at"),
        })
        .collect())
}

/// Extracts `host:port` from an RTSP or HTTP URL for TCP reachability probing.
fn extract_host_port(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (default_port, rest) = if let Some(s) = trimmed.strip_prefix("rtsp://") {
        (554u16, s)
    } else if let Some(s) = trimmed.strip_prefix("rtsps://") {
        (322u16, s)
    } else if let Some(s) = trimmed.strip_prefix("http://") {
        (80u16, s)
    } else if let Some(s) = trimmed.strip_prefix("https://") {
        (443u16, s)
    } else {
        (554u16, trimmed)
    };

    // Strip path/query
    let authority = rest.split('/').next().unwrap_or("").split('?').next().unwrap_or("");
    // Strip optional user:pass@
    let host_port = authority.rsplit('@').next().unwrap_or("").trim();
    if host_port.is_empty() {
        return None;
    }

    // Handle IPv6 bracketed host or IPv4/hostname
    if host_port.starts_with('[') {
        if host_port.contains("]:") {
            Some(host_port.to_string())
        } else {
            Some(format!("{}:{}", host_port, default_port))
        }
    } else if host_port.contains(':') {
        Some(host_port.to_string())
    } else {
        Some(format!("{}:{}", host_port, default_port))
    }
}

async fn probe_rtsp_tcp(rtsp_url: &str) -> bool {
    let Some(addr) = extract_host_port(rtsp_url) else {
        return false;
    };

    match timeout(TCP_PROBE_TIMEOUT, TcpStream::connect(&addr)).await {
        Ok(Ok(_stream)) => true,
        Ok(Err(err)) => {
            warn!(addr = %addr, error = %err, "Camera TCP probe failed");
            false
        }
        Err(_) => {
            warn!(addr = %addr, "Camera TCP probe timed out after 2s");
            false
        }
    }
}

/// Dynamically probes configured RTSP URLs (`CAMERA_RTSP_URLS` env + DB entries)
/// with 2-second TCP reachability checks, updates `online` and `last_heartbeat`,
/// and returns the live camera inventory without any hardcoded camera count.
pub async fn discover_cameras(
    pool: &PgPool,
    config: &AppConfig,
) -> Result<DiscoverCamerasResult, String> {
    let existing = fetch_all_cameras(pool)
        .await
        .map_err(|e| format!("Failed reading camera_status: {}", e))?;

    // Upsert any newly configured RTSP URLs from CAMERA_RTSP_URLS env var
    let mut next_index = existing.len() + 1;
    for raw_entry in &config.camera_rtsp_urls {
        let trimmed = raw_entry.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Supports either `cam_id=rtsp://...` or bare `rtsp://...`
        let (explicit_id, url) = if let Some((left, right)) = trimmed.split_once('=') {
            if !left.contains("://") && right.contains("://") {
                (Some(left.trim().to_string()), right.trim().to_string())
            } else {
                (None, trimmed.to_string())
            }
        } else {
            (None, trimmed.to_string())
        };

        let already_known = existing.iter().any(|c| {
            c.rtsp_url.as_deref() == Some(url.as_str())
                || explicit_id.as_deref().map(|id| id == c.id).unwrap_or(false)
        });

        if let Some(ref cam_id) = explicit_id {
            if existing.iter().any(|c| c.id == *cam_id) {
                let _ = sqlx::query(
                    "UPDATE public.camera_status SET rtsp_url = $1, auto_detected = TRUE, updated_at = NOW() WHERE id = $2",
                )
                .bind(&url)
                .bind(cam_id)
                .execute(pool)
                .await;
                continue;
            }
        }

        if !already_known {
            let new_id = explicit_id.unwrap_or_else(|| {
                let id = format!("cam_{}", next_index);
                next_index += 1;
                id
            });
            let new_name = format!("Auto Camera {}", new_id);
            let _ = sqlx::query(
                r#"
                INSERT INTO public.camera_status
                    (id, name, zone, rtsp_url, role, count_visitors, dwell_threshold_secs, online, auto_detected, updated_at)
                VALUES ($1, $2, 'Auto-Discovered Zone', $3, 'front_apron', TRUE, 15, FALSE, TRUE, NOW())
                ON CONFLICT (id) DO UPDATE SET
                    rtsp_url = EXCLUDED.rtsp_url,
                    auto_detected = TRUE,
                    updated_at = NOW()
                "#,
            )
            .bind(&new_id)
            .bind(&new_name)
            .bind(&url)
            .execute(pool)
            .await;
        }
    }

    let current = fetch_all_cameras(pool)
        .await
        .map_err(|e| format!("Failed reloading camera_status: {}", e))?;

    let mut probed_count = 0usize;
    for cam in &current {
        if let Some(ref url) = cam.rtsp_url {
            if !url.trim().is_empty() {
                probed_count += 1;
                let reachable = probe_rtsp_tcp(url).await;
                let _ = sqlx::query(
                    "UPDATE public.camera_status SET online = $1, last_heartbeat = NOW(), updated_at = NOW() WHERE id = $2",
                )
                .bind(reachable)
                .bind(&cam.id)
                .execute(pool)
                .await;
            }
        } else {
            let _ = sqlx::query(
                "UPDATE public.camera_status SET last_heartbeat = NOW(), updated_at = NOW() WHERE id = $1",
            )
            .bind(&cam.id)
            .execute(pool)
            .await;
        }
    }

    let updated = fetch_all_cameras(pool)
        .await
        .map_err(|e| format!("Failed reading updated camera_status: {}", e))?;

    let online_count = updated.iter().filter(|c| c.online).count();
    let total_count = updated.len();
    info!(online_count, total_count, probed_count, "Camera discovery completed");

    Ok(DiscoverCamerasResult {
        cameras: updated,
        online_count,
        total_count,
        probed_count,
        discovered_at: Utc::now(),
    })
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn build_offline_svg_data_url(camera_id: &str, camera_name: &str, captured_at: DateTime<Utc>) -> String {
    let safe_name = escape_xml(camera_name);
    let safe_id = escape_xml(camera_id);
    let ts = captured_at.format("%Y-%m-%d %H:%M:%S UTC").to_string();

    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1280 720" width="1280" height="720">
  <defs>
    <pattern id="grid" width="64" height="64" patternUnits="userSpaceOnUse">
      <path d="M 64 0 L 0 0 0 64" fill="none" stroke="#1e293b" stroke-width="1"/>
    </pattern>
  </defs>
  <rect width="1280" height="720" fill="#0f172a"/>
  <rect width="1280" height="720" fill="url(#grid)"/>
  <rect x="36" y="32" width="1208" height="656" rx="14" fill="none" stroke="#334155" stroke-width="2" stroke-dasharray="10 8"/>
  <rect x="56" y="52" width="248" height="36" rx="8" fill="#1e293b" stroke="#475569" stroke-width="1"/>
  <circle cx="76" cy="70" r="6" fill="#f59e0b"/>
  <text x="94" y="75" fill="#f8fafc" font-family="ui-sans-serif, system-ui, sans-serif" font-size="14" font-weight="600">OFFLINE STILL PREVIEW</text>
  <text x="640" y="330" text-anchor="middle" fill="#e2e8f0" font-family="ui-sans-serif, system-ui, sans-serif" font-size="36" font-weight="700">{safe_name}</text>
  <text x="640" y="374" text-anchor="middle" fill="#94a3b8" font-family="ui-monospace, monospace" font-size="18">Camera ID: {safe_id} | Single Frame Reference</text>
  <text x="640" y="416" text-anchor="middle" fill="#64748b" font-family="ui-sans-serif, system-ui, sans-serif" font-size="16">RTSP feed unreachable or not set. You can still draw normalized polygon zones on this canvas.</text>
  <text x="1224" y="668" text-anchor="end" fill="#94a3b8" font-family="ui-monospace, monospace" font-size="15">{ts}</text>
</svg>"##
    );

    format!("data:image/svg+xml;base64,{}", STANDARD.encode(svg.as_bytes()))
}

/// Captures ONE single still frame via ffmpeg with an 8-second timeout (never a live stream).
/// Gracefully falls back to a clean SVG placeholder if RTSP is missing or unreachable.
pub async fn capture_single_snapshot(
    rtsp_url: Option<&str>,
    camera_id: &str,
    camera_name: &str,
) -> SnapshotResult {
    let now = Utc::now();

    if let Some(url) = rtsp_url.map(str::trim).filter(|u| !u.is_empty()) {
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-rtsp_transport",
            "tcp",
            "-i",
            url,
            "-frames:v",
            "1",
            "-q:v",
            "3",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-",
        ]);

        match timeout(FFMPEG_SNAPSHOT_TIMEOUT, cmd.output()).await {
            Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => {
                let encoded = STANDARD.encode(&output.stdout);
                return SnapshotResult {
                    camera_id: camera_id.to_string(),
                    camera_name: camera_name.to_string(),
                    data_url: format!("data:image/jpeg;base64,{}", encoded),
                    source: "rtsp_ffmpeg".to_string(),
                    captured_at: now,
                    message: "Captured single still frame from RTSP camera.".to_string(),
                };
            }
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(
                    camera_id = %camera_id,
                    status = ?output.status.code(),
                    stderr = %stderr.trim(),
                    "ffmpeg snapshot exited with error; returning offline placeholder"
                );
            }
            Ok(Err(err)) => {
                warn!(
                    camera_id = %camera_id,
                    error = %err,
                    "Failed to spawn ffmpeg; returning offline placeholder"
                );
            }
            Err(_) => {
                warn!(
                    camera_id = %camera_id,
                    "ffmpeg snapshot timed out after 8s; returning offline placeholder"
                );
            }
        }
    }

    SnapshotResult {
        camera_id: camera_id.to_string(),
        camera_name: camera_name.to_string(),
        data_url: build_offline_svg_data_url(camera_id, camera_name, now),
        source: "offline_placeholder".to_string(),
        captured_at: now,
        message: "Camera offline or RTSP URL not configured. Showing still placeholder.".to_string(),
    }
}
