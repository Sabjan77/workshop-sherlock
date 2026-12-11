-- Workshop Sherlock (Sarita Grill Udhyog)
-- Migration 002: Camera zone polygons, dynamic camera metadata, and admin settings

-- 1. Extend public.camera_status with RTSP, role, dwell threshold, and polygon masks
ALTER TABLE public.camera_status
    ADD COLUMN IF NOT EXISTS rtsp_url TEXT,
    ADD COLUMN IF NOT EXISTS role TEXT NOT NULL DEFAULT 'front_apron'
        CHECK (role IN ('front_apron', 'inside_bay', 'rear_perimeter')),
    ADD COLUMN IF NOT EXISTS count_visitors BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS dwell_threshold_secs INTEGER NOT NULL DEFAULT 15,
    ADD COLUMN IF NOT EXISTS include_polygons JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS exclude_polygons JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS last_snapshot_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS auto_detected BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW();

CREATE INDEX IF NOT EXISTS idx_camera_status_role ON public.camera_status (role);

-- 2. Replace legacy seeded camera IDs with the 3-camera workshop layout (dynamic for any N cameras)
DELETE FROM public.camera_status WHERE id IN ('cam_4', 'cam4', 'cam1', 'cam2', 'cam3');

INSERT INTO public.camera_status (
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
    updated_at
) VALUES
(
    'cam_1',
    'Front of Shop',
    'Shop Front & Road Apron',
    NULL,
    'front_apron',
    TRUE,
    15,
    '[[{"x": 0.12, "y": 0.36}, {"x": 0.88, "y": 0.36}, {"x": 0.94, "y": 0.78}, {"x": 0.06, "y": 0.78}]]'::jsonb,
    '[[{"x": 0.0, "y": 0.80}, {"x": 1.0, "y": 0.80}, {"x": 1.0, "y": 1.0}, {"x": 0.0, "y": 1.0}], [{"x": 0.0, "y": 0.0}, {"x": 0.10, "y": 0.0}, {"x": 0.10, "y": 0.80}, {"x": 0.0, "y": 0.80}]]'::jsonb,
    TRUE,
    TRUE,
    NOW()
),
(
    'cam_2',
    'Inside Work Area & Office',
    'Welding Bay & Office',
    NULL,
    'inside_bay',
    TRUE,
    0,
    '[[{"x": 0.03, "y": 0.05}, {"x": 0.97, "y": 0.05}, {"x": 0.97, "y": 0.96}, {"x": 0.03, "y": 0.96}]]'::jsonb,
    '[]'::jsonb,
    TRUE,
    TRUE,
    NOW()
),
(
    'cam_3',
    'Back Side of Shop',
    'Rear Storage & Exit',
    NULL,
    'rear_perimeter',
    FALSE,
    0,
    '[[{"x": 0.05, "y": 0.10}, {"x": 0.95, "y": 0.10}, {"x": 0.95, "y": 0.92}, {"x": 0.05, "y": 0.92}]]'::jsonb,
    '[]'::jsonb,
    TRUE,
    TRUE,
    NOW()
)
ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name,
    zone = EXCLUDED.zone,
    role = EXCLUDED.role,
    count_visitors = EXCLUDED.count_visitors,
    dwell_threshold_secs = EXCLUDED.dwell_threshold_secs,
    include_polygons = EXCLUDED.include_polygons,
    exclude_polygons = EXCLUDED.exclude_polygons,
    auto_detected = EXCLUDED.auto_detected,
    updated_at = NOW();

-- 3. Admin runtime settings table
CREATE TABLE IF NOT EXISTS public.admin_settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

ALTER TABLE public.admin_settings ENABLE ROW LEVEL SECURITY;

INSERT INTO public.admin_settings (key, value, updated_at) VALUES
    ('dedup_cooldown_mins', '10'::jsonb, NOW()),
    ('cross_cam_handoff_secs', '30'::jsonb, NOW()),
    ('staff_interaction_secs', '8'::jsonb, NOW()),
    ('auto_discovery_enabled', 'true'::jsonb, NOW()),
    ('whatsapp_rear_alerts', 'true'::jsonb, NOW())
ON CONFLICT (key) DO NOTHING;
