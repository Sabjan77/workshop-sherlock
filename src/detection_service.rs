use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CameraRole {
    FrontApron,
    InsideBay,
    RearPerimeter,
}

impl CameraRole {
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "inside_bay" => Self::InsideBay,
            "rear_perimeter" => Self::RearPerimeter,
            _ => Self::FrontApron,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FrontApron => "front_apron",
            Self::InsideBay => "inside_bay",
            Self::RearPerimeter => "rear_perimeter",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CameraDetectionConfig {
    pub camera_id: String,
    pub role: CameraRole,
    pub count_visitors: bool,
    pub dwell_threshold_secs: i64,
    pub include_polygons: Vec<Vec<Point>>,
    pub exclude_polygons: Vec<Vec<Point>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct DetectionThresholds {
    pub dedup_cooldown_mins: i64,
    pub cross_cam_handoff_secs: i64,
    pub staff_interaction_secs: i64,
}

impl Default for DetectionThresholds {
    fn default() -> Self {
        Self {
            dedup_cooldown_mins: 10,
            cross_cam_handoff_secs: 30,
            staff_interaction_secs: 8,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DetectionEvent {
    pub camera_id: String,
    pub track_id: String,
    pub bbox: BoundingBox,
    #[serde(default)]
    pub matched_staff_id: Option<String>,
    #[serde(default)]
    pub is_family: bool,
    #[serde(default)]
    pub near_staff: bool,
    #[serde(default)]
    pub person_label: Option<String>,
    #[serde(default = "Utc::now")]
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DetectionOutcome {
    pub inside_monitored_area: bool,
    pub counted_as_visitor: bool,
    pub merged_from_front_apron: bool,
    pub deduplicated: bool,
    pub staff_heartbeat_id: Option<String>,
    pub trigger_rear_security_alert: bool,
    pub dwell_secs: f64,
    pub decision_reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TrackKey {
    camera_id: String,
    track_id: String,
}

#[derive(Debug, Clone)]
struct TrackState {
    first_inside_at: DateTime<Utc>,
    last_seen_at: DateTime<Utc>,
    dwell_secs: f64,
    counted: bool,
    rear_alerted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct RecentVisitorEntry {
    camera_id: String,
    track_id: String,
    role: CameraRole,
    person_label: Option<String>,
    counted_at: DateTime<Utc>,
    handed_off: bool,
}

#[derive(Debug, Default)]
struct RecentVisitorCache {
    entries: Vec<RecentVisitorEntry>,
}

impl RecentVisitorCache {
    fn prune(&mut self, now: DateTime<Utc>, cooldown_mins: i64) {
        let cutoff = now - Duration::minutes(cooldown_mins.max(1));
        self.entries.retain(|e| e.counted_at >= cutoff);
    }

    fn is_in_cooldown(
        &self,
        camera_id: &str,
        track_id: &str,
        person_label: Option<&str>,
        now: DateTime<Utc>,
        cooldown_mins: i64,
    ) -> bool {
        let cutoff = now - Duration::minutes(cooldown_mins.max(1));
        self.entries.iter().any(|e| {
            if e.counted_at < cutoff {
                return false;
            }
            let same_track = e.camera_id == camera_id && e.track_id == track_id;
            let same_person = match (person_label, e.person_label.as_deref()) {
                (Some(a), Some(b)) if !a.trim().is_empty() && !b.trim().is_empty() => {
                    a.eq_ignore_ascii_case(b)
                }
                _ => false,
            };
            same_track || same_person
        })
    }

    fn claim_front_apron_handoff(&mut self, now: DateTime<Utc>, handoff_secs: i64) -> bool {
        let cutoff = now - Duration::seconds(handoff_secs.max(0));
        if let Some(entry) = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| e.role == CameraRole::FrontApron && !e.handed_off && e.counted_at >= cutoff)
        {
            entry.handed_off = true;
            return true;
        }
        false
    }

    fn record(&mut self, entry: RecentVisitorEntry) {
        self.entries.push(entry);
    }
}

/// Ray-casting point-in-polygon check on normalized [0.0..1.0] coordinates.
pub fn point_in_polygon(pt: Point, poly: &[Point]) -> bool {
    if poly.len() < 3 {
        return false;
    }

    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;

    for i in 0..n {
        let xi = poly[i].x;
        let yi = poly[i].y;
        let xj = poly[j].x;
        let yj = poly[j].y;

        let crosses_y = (yi > pt.y) != (yj > pt.y);
        if crosses_y {
            let intersect_x = (xj - xi) * (pt.y - yi) / (yj - yi) + xi;
            if pt.x < intersect_x {
                inside = !inside;
            }
        }
        j = i;
    }

    inside
}

/// Strict boundary enforcement using the person's ground-contact feet point.
///
/// 1. Extracts feet point: fx = (bbox.x1 + bbox.x2) / 2.0, fy = bbox.y2.
/// 2. If any exclude polygon contains the feet point, immediately returns false.
/// 3. If include_polygons is non-empty, returns true ONLY if feet are inside at least one include polygon.
pub fn is_feet_inside_monitored_area(
    bbox: BoundingBox,
    include_polygons: &[Vec<Point>],
    exclude_polygons: &[Vec<Point>],
) -> bool {
    let feet = Point {
        x: (bbox.x1 + bbox.x2) / 2.0,
        y: bbox.y2,
    };

    if exclude_polygons
        .iter()
        .any(|poly| point_in_polygon(feet, poly))
    {
        return false;
    }

    if !include_polygons.is_empty() {
        return include_polygons
            .iter()
            .any(|poly| point_in_polygon(feet, poly));
    }

    true
}

pub struct DetectionEngine {
    tracks: Mutex<HashMap<TrackKey, TrackState>>,
    recent_visitors: Mutex<RecentVisitorCache>,
    thresholds: Mutex<DetectionThresholds>,
}

impl DetectionEngine {
    pub fn new(thresholds: DetectionThresholds) -> Self {
        Self {
            tracks: Mutex::new(HashMap::new()),
            recent_visitors: Mutex::new(RecentVisitorCache::default()),
            thresholds: Mutex::new(thresholds),
        }
    }

    pub fn update_thresholds(&self, thresholds: DetectionThresholds) {
        if let Ok(mut guard) = self.thresholds.lock() {
            *guard = thresholds;
        }
    }

    pub fn current_thresholds(&self) -> DetectionThresholds {
        self.thresholds
            .lock()
            .map(|g| *g)
            .unwrap_or_default()
    }

    pub fn process_detection(
        &self,
        event: &DetectionEvent,
        cam: &CameraDetectionConfig,
    ) -> DetectionOutcome {
        let now = event.timestamp;
        let thresholds = self.current_thresholds();

        let inside = is_feet_inside_monitored_area(
            event.bbox,
            &cam.include_polygons,
            &cam.exclude_polygons,
        );

        let key = TrackKey {
            camera_id: event.camera_id.clone(),
            track_id: event.track_id.clone(),
        };

        if !inside {
            if let Ok(mut tracks) = self.tracks.lock() {
                tracks.remove(&key);
            }
            return DetectionOutcome {
                inside_monitored_area: false,
                counted_as_visitor: false,
                merged_from_front_apron: false,
                deduplicated: false,
                staff_heartbeat_id: None,
                trigger_rear_security_alert: false,
                dwell_secs: 0.0,
                decision_reason: "outside_monitored_boundary".to_string(),
            };
        }

        // Staff and family are never counted as visitors
        if event.matched_staff_id.is_some() || event.is_family {
            let reason = if event.is_family {
                "family_member_ignored"
            } else {
                "staff_attendance_heartbeat"
            };
            return DetectionOutcome {
                inside_monitored_area: true,
                counted_as_visitor: false,
                merged_from_front_apron: false,
                deduplicated: false,
                staff_heartbeat_id: event.matched_staff_id.clone(),
                trigger_rear_security_alert: false,
                dwell_secs: 0.0,
                decision_reason: reason.to_string(),
            };
        }

        let mut tracks = self.tracks.lock().expect("detection track lock poisoned");
        let mut cache = self
            .recent_visitors
            .lock()
            .expect("recent visitor cache lock poisoned");

        // Prune expired state
        let track_expiry = now - Duration::minutes(thresholds.dedup_cooldown_mins.max(1));
        tracks.retain(|_, st| st.last_seen_at >= track_expiry);
        cache.prune(now, thresholds.dedup_cooldown_mins);

        // Rear perimeter or visitor-counting disabled cameras never count visitors
        if cam.role == CameraRole::RearPerimeter || !cam.count_visitors {
            let mut trigger_alert = false;
            if cam.role == CameraRole::RearPerimeter {
                let state = tracks.entry(key).or_insert(TrackState {
                    first_inside_at: now,
                    last_seen_at: now,
                    dwell_secs: 0.0,
                    counted: false,
                    rear_alerted_at: None,
                });
                state.last_seen_at = now;

                let alert_cooldown = Duration::seconds(60);
                let should_alert = match state.rear_alerted_at {
                    None => true,
                    Some(prev) => now - prev >= alert_cooldown,
                };
                if should_alert {
                    state.rear_alerted_at = Some(now);
                    trigger_alert = true;
                }
            }

            return DetectionOutcome {
                inside_monitored_area: true,
                counted_as_visitor: false,
                merged_from_front_apron: false,
                deduplicated: !trigger_alert && cam.role == CameraRole::RearPerimeter,
                staff_heartbeat_id: None,
                trigger_rear_security_alert: trigger_alert,
                dwell_secs: 0.0,
                decision_reason: if trigger_alert {
                    "rear_perimeter_security_alert".to_string()
                } else {
                    "visitor_counting_disabled".to_string()
                },
            };
        }

        // Update or create continuous track state
        let state = tracks.entry(key).or_insert(TrackState {
            first_inside_at: now,
            last_seen_at: now,
            dwell_secs: 0.0,
            counted: false,
            rear_alerted_at: None,
        });

        let gap_secs = (now - state.last_seen_at).num_seconds();
        if gap_secs > 30 {
            state.first_inside_at = now;
            state.last_seen_at = now;
            state.dwell_secs: 0.0;
            state.counted = false;
        } else if now > state.last_seen_at {
            let delta_ms = (now - state.last_seen_at).num_milliseconds().max(0) as f64;
            state.dwell_secs += delta_ms / 1000.0;
            state.last_seen_at = now;
        }

        if state.counted {
            return DetectionOutcome {
                inside_monitored_area: true,
                counted_as_visitor: false,
                merged_from_front_apron: false,
                deduplicated: true,
                staff_heartbeat_id: None,
                trigger_rear_security_alert: false,
                dwell_secs: state.dwell_secs,
                decision_reason: "track_already_counted".to_string(),
            };
        }

        match cam.role {
            CameraRole::FrontApron => {
                let required_dwell = if event.near_staff {
                    cam.dwell_threshold_secs
                        .min(thresholds.staff_interaction_secs)
                        .max(0) as f64
                } else {
                    cam.dwell_threshold_secs.max(0) as f64
                };

                if state.dwell_secs < required_dwell {
                    return DetectionOutcome {
                        inside_monitored_area: true,
                        counted_as_visitor: false,
                        merged_from_front_apron: false,
                        deduplicated: false,
                        staff_heartbeat_id: None,
                        trigger_rear_security_alert: false,
                        dwell_secs: state.dwell_secs,
                        decision_reason: "front_apron_dwelling".to_string(),
                    };
                }

                if cache.is_in_cooldown(
                    &event.camera_id,
                    &event.track_id,
                    event.person_label.as_deref(),
                    now,
                    thresholds.dedup_cooldown_mins,
                ) {
                    state.counted = true;
                    return DetectionOutcome {
                        inside_monitored_area: true,
                        counted_as_visitor: false,
                        merged_from_front_apron: false,
                        deduplicated: true,
                        staff_heartbeat_id: None,
                        trigger_rear_security_alert: false,
                        dwell_secs: state.dwell_secs,
                        decision_reason: "visitor_cooldown_deduplicated".to_string(),
                    };
                }

                state.counted = true;
                cache.record(RecentVisitorEntry {
                    camera_id: event.camera_id.clone(),
                    track_id: event.track_id.clone(),
                    role: CameraRole::FrontApron,
                    person_label: event.person_label.clone(),
                    counted_at: now,
                    handed_off: false,
                });

                DetectionOutcome {
                    inside_monitored_area: true,
                    counted_as_visitor: true,
                    merged_from_front_apron: false,
                    deduplicated: false,
                    staff_heartbeat_id: None,
                    trigger_rear_security_alert: false,
                    dwell_secs: state.dwell_secs,
                    decision_reason: "front_apron_dwell_confirmed".to_string(),
                }
            }
            CameraRole::InsideBay => {
                let required_dwell = cam.dwell_threshold_secs.max(0) as f64;
                if state.dwell_secs < required_dwell {
                    return DetectionOutcome {
                        inside_monitored_area: true,
                        counted_as_visitor: false,
                        merged_front_front_apron: false,
                        deduplicated: false,
                        staff_heartbeat_id: None,
                        trigger_rear_security_alert: false,
                        dwell_secs: state.dwell_secs,
                        decision_reason: "inside_bay_dwelling".to_string(),
                    };
                }

                if cache.is_in_cooldown(
                    &event.camera_id,
                    &event.track_id,
                    event.person_label.as_deref(),
                    now,
                    thresholds.dedup_cooldown_mins,
                ) {
                    state.counted = true;
                    return DetectionOutcome {
                        inside_monitored_area: true,
                        counted_as_visitor: false,
                        merged_from_front_apron: false,
                        deduplicated: true,
                        staff_heartbeat_id: None,
                        trigger_rear_security_alert: false,
                        dwell_secs: state.dwell_secs,
                        decision_reason: "visitor_cooldown_deduplicated".to_string(),
                    };
                }

                // Merge with recent front_apron visitor within cross-camera handoff window
                if cache.claim_front_apron_handoff(now, thresholds.cross_cam_handoff_secs) {
                    state.counted = true;
                    return DetectionOutcome {
                        inside_monitored_area: true,
                        counted_as_visitor: false,
                        merged_from_front_apron: true,
                        deduplicated: true,
                        staff_heartbeat_id: None,
                        trigger_rear_security_alert: false,
                        dwell_secs: state.dwell_secs,
                        decision_reason: "merged_from_front_apron_handoff".to_string(),
                    };
                }

                state.counted = true;
                cache.record(RecentVisitorEntry {
                    camera_id: event.camera_id.clone(),
                    track_id: event.track_id.clone(),
                    role: CameraRole::InsideBay,
                    person_label: event.person_label.clone(),
                    counted_at: now,
                    handed_off: true,
                });

                DetectionOutcome {
                    inside_monitored_area: true,
                    counted_as_visitor: true,
                    merged_from_front_apron: false,
                    deduplicated: false,
                    staff_heartbeat_id: None,
                    trigger_rear_security_alert: false,
                    dwell_secs: state.dwell_secs,
                    decision_reason: "inside_bay_confirmed".to_string(),
                }
            }
            CameraRole::RearPerimeter => unreachable!("handled above"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apron_polygon() -> Vec<Point> {
        vec![
            Point { x: 0.10, y: 0.35 },
            Point { x: 0.90, y: 0.35 },
            Point { x: 0.90, y: 0.80 },
            Point { x: 0.10, y: 0.80 },
        ]
    }

    fn road_exclude_polygon() -> Vec<Point> {
        vec![
            Point { x: 0.00, y: 0.75 },
            Point { x: 1.00, y: 0.75 },
            Point { x: 1.00, y: 1.00 },
            Point { x: 0.00, y: 1.00 },
        ]
    }

    fn front_cam_config() -> CameraDetectionConfig {
        CameraDetectionConfig {
            camera_id: "cam_1".to_string(),
            role: CameraRole::FrontApron,
            count_visitors: true,
            dwell_threshold_secs: 15,
            include_polygons: vec![apron_polygon()],
            exclude_polygons: vec![road_exclude_polygon()],
        }
    }

    fn inside_cam_config() -> CameraDetectionConfig {
        CameraDetectionConfig {
            camera_id: "cam_2".to_string(),
            role: CameraRole::InsideBay,
            count_visitors: true,
            dwell_threshold_secs: 0,
            include_polygons: vec![vec![
                Point { x: 0.05, y: 0.05 },
                Point { x: 0.95, y: 0.05 },
                Point { x: 0.95, y: 0.95 },
                Point { x: 0.05, y: 0.95 },
            ]],
            exclude_polygons: vec![],
        }
    }

    fn rear_cam_config() -> CameraDetectionConfig {
        CameraDetectionConfig {
            camera_id: "cam_3".to_string(),
            role: CameraRole::RearPerimeter,
            count_visitors: false,
            dwell_threshold_secs: 0,
            include_polygons: vec![vec![
                Point { x: 0.05, y: 0.05 },
                Point { x: 0.95, y: 0.05 },
                Point { x: 0.95, y: 0.95 },
                Point { x: 0.05, y: 0.95 },
            ]],
            exclude_polygons: vec![],
        }
    }

    #[test]
    fn test_point_in_polygon_ray_casting() {
        let poly = apron_polygon();
        assert!(point_in_polygon(Point { x: 0.50, y: 0.55 }, &poly));
        assert!(!point_in_polygon(Point { x: 0.05, y: 0.55 }, &poly));
        assert!(!point_in_polygon(Point { x: 0.50, y: 0.20 }, &poly));
        assert!(!point_in_polygon(Point { x: 0.50, y: 0.55 }, &poly[..2]));
    }

    #[test]
    fn test_exclusion_mask_precedence() {
        let include = vec![apron_polygon()];
        let exclude = vec![road_exclude_polygon()];

        // Feet at (0.50, 0.77) lie in both include (y<=0.80) and exclude (y>=0.75) -> excluded
        let overlapping_road_bbox = BoundingBox {
            x1: 0.40,
            y1: 0.40,
            x2: 0.60,
            y2: 0.77,
        };
        assert!(!is_feet_inside_monitored_area(
            overlapping_road_bbox,
            &include,
            &exclude
        ));

        // Feet at (0.50, 0.65) lie strictly inside include and outside exclude -> monitored
        let apron_bbox = BoundingBox {
            x1: 0.40,
            y1: 0.30,
            x2: 0.60,
            y2: 0.65,
        };
        assert!(is_feet_inside_monitored_area(
            apron_bbox, &include, &exclude
        ));

        // Feet at (0.04, 0.50) lie outside include -> ignored
        let outside_bbox = BoundingBox {
            x1: 0.01,
            y1: 0.20,
            x2: 0.07,
            y2: 0.50,
        };
        assert!(!is_feet_inside_monitored_area(
            outside_bbox,
            &include,
            &exclude
        ));
    }

    #[test]
    fn test_front_apron_dwell_promotion_and_staff_interaction() {
        let engine = DetectionEngine::new(DetectionThresholds::default());
        let cam = front_cam_config();
        let t0 = Utc::now();
        let bbox = BoundingBox {
            x1: 0.40,
            y1: 0.25,
            x2: 0.60,
            y2: 0.65,
        };

        // Initial detection at t=0s -> dwelling
        let res0 = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0,
            },
            &cam,
        );
        assert!(res0.inside_monitored_area);
        assert!(!res0.counted_as_visitor);

        // At t=10s -> still below 15s threshold
        let res1 = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(10),
            },
            &cam,
        );
        assert!(!res1.counted_as_visitor);

        // At t=16s -> promoted to confirmed visitor
        let res2 = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(16),
            },
            &cam,
        );
        assert!(res2.counted_as_visitor);
        assert!(!res2.deduplicated);

        // At t=20s -> same track deduplicated
        let res3 = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(20),
            },
            &cam,
        );
        assert!(!res3.counted_as_visitor);
        assert!(res3.deduplicated);

        // Staff interaction shortcut (8s instead of 15s)
        let _ = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_2".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: true,
                person_label: None,
                timestamp: t0 + Duration::seconds(30),
            },
            &cam,
        );
        let res_staff_near = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "trk_2".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: true,
                person_label: None,
                timestamp: t0 + Duration::seconds(39),
            },
            &cam,
        );
        assert!(res_staff_near.counted_as_visitor);
    }

    #[test]
    fn test_cross_camera_handoff_deduplication() {
        let engine = DetectionEngine::new(DetectionThresholds::default());
        let front_cam = front_cam_config();
        let inside_cam = inside_cam_config();
        let t0 = Utc::now();
        let bbox = BoundingBox {
            x1: 0.40,
            y1: 0.25,
            x2: 0.60,
            y2: 0.65,
        };

        // Customer dwells on front apron and gets counted at t=15s
        let _ = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "front_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0,
            },
            &front_cam,
        );
        let front_confirmed = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_1".to_string(),
                track_id: "front_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(15),
            },
            &front_cam,
        );
        assert!(front_confirmed.counted_as_visitor);

        // Customer walks into inside_bay 12 seconds later (within 30s handoff) -> merged, NOT double-counted
        let inside_merged = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_2".to_string(),
                track_id: "inside_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(27),
            },
            &inside_cam,
        );
        assert!(!inside_merged.counted_as_visitor);
        assert!(inside_merged.merged_from_front_apron);

        // A second distinct customer enters inside_bay immediately -> counted
        let inside_second = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_2".to_string(),
                track_id: "inside_2".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0 + Duration::seconds(29),
            },
            &inside_cam,
        );
        assert!(inside_second.counted_as_visitor);
        assert!(!inside_second.merged_from_front_apron);
    }

    #[test]
    fn test_rear_perimeter_security_alert_and_staff_exclusion() {
        let engine = DetectionEngine::new(DetectionThresholds::default());
        let rear_cam = rear_cam_config();
        let t0 = Utc::now();
        let bbox = BoundingBox {
            x1: 0.30,
            y1: 0.20,
            x2: 0.50,
            y2: 0.70,
        };

        // Staff on rear perimeter: heartbeat only, no alert, no visitor count
        let staff_res = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_3".to_string(),
                track_id: "rear_staff".to_string(),
                bbox,
                matched_staff_id: Some("t1".to_string()),
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0,
            },
            &rear_cam,
        );
        assert!(!staff_res.counted_as_visitor);
        assert!(!staff_res.trigger_rear_security_alert);
        assert_eq!(staff_res.staff_heartbeat_id.as_deref(), Some("t1"));

        // Unknown person on rear perimeter: never visitor, triggers security alert
        let intruder_res = engine.process_detection(
            &DetectionEvent {
                camera_id: "cam_3".to_string(),
                track_id: "rear_unknown_1".to_string(),
                bbox,
                matched_staff_id: None,
                is_family: false,
                near_staff: false,
                person_label: None,
                timestamp: t0,
            },
            &rear_cam,
        );
        assert!(!intruder_res.counted_as_visitor);
        assert!(intruder_res.trigger_rear_security_alert);
    }
}
