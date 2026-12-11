-- Workshop Sherlock (Sarita Grill Udhyog)
-- Initial PostgreSQL / Supabase schema migration
CREATE EXTENSION IF NOT EXISTS pgcrypto;

-- 1. Staff directory & real-time floor/field status
CREATE TABLE IF NOT EXISTS public.staff (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'Technician',
    status TEXT NOT NULL DEFAULT 'floor' CHECK (status IN ('floor', 'field', 'absent')),
    camera_zone TEXT,
    current_site TEXT,
    current_owner TEXT,
    current_job TEXT,
    field_lat DOUBLE PRECISION,
    field_lng DOUBLE PRECISION,
    field_started_at TIMESTAMPTZ,
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 2. Pure worker groups (Group A, Group B, Group C - user-renamable)
CREATE TABLE IF NOT EXISTS public.worker_groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS public.worker_group_members (
    group_id TEXT NOT NULL REFERENCES public.worker_groups(id) ON DELETE CASCADE,
    staff_id TEXT NOT NULL REFERENCES public.staff(id) ON DELETE CASCADE,
    PRIMARY KEY (group_id, staff_id)
);

-- 3. Multi-technician auto-GPS field dispatch & work history
CREATE TABLE IF NOT EXISTS public.field_work_history (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    group_id TEXT REFERENCES public.worker_groups(id) ON DELETE SET NULL,
    group_name TEXT,
    staff_ids TEXT[] NOT NULL,
    staff_names TEXT[] NOT NULL,
    owner_name TEXT NOT NULL,
    site_name TEXT NOT NULL,
    job_type TEXT NOT NULL,
    latitude DOUBLE PRECISION,
    longitude DOUBLE PRECISION,
    gps_accuracy_m DOUBLE PRECISION,
    source TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'voice', 'whatsapp')),
    dispatched_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    returned_at TIMESTAMPTZ,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'completed'))
);
CREATE INDEX IF NOT EXISTS idx_field_work_history_dispatched ON public.field_work_history (dispatched_at DESC);
CREATE INDEX IF NOT EXISTS idx_field_work_history_status ON public.field_work_history (status);

-- 4. Attendance shifts (managed by CCTV + field override + 2h dead-man switch)
CREATE TABLE IF NOT EXISTS public.attendance_logs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    staff_id TEXT NOT NULL REFERENCES public.staff(id) ON DELETE CASCADE,
    shift_date DATE NOT NULL DEFAULT CURRENT_DATE,
    entry_time TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    exit_time TIMESTAMPTZ,
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    source TEXT NOT NULL DEFAULT 'cctv' CHECK (source IN ('cctv', 'field_gps', 'voice', 'manual')),
    field_override BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT
);
CREATE INDEX IF NOT EXISTS idx_attendance_active ON public.attendance_logs (staff_id, shift_date) WHERE exit_time IS NULL;

-- 5. Dynamic CCTV camera status
CREATE TABLE IF NOT EXISTS public.camera_status (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    zone TEXT NOT NULL,
    online BOOLEAN NOT NULL DEFAULT TRUE,
    last_heartbeat TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 6. Hourly walk-in visitor volume & 8-week forecast baseline
CREATE TABLE IF NOT EXISTS public.hourly_visitor_volume (
    id BIGSERIAL PRIMARY KEY,
    recorded_date DATE NOT NULL DEFAULT CURRENT_DATE,
    hour_of_day SMALLINT NOT NULL CHECK (hour_of_day BETWEEN 0 AND 23),
    walkin_visitors INT NOT NULL DEFAULT 0,
    active_staff INT NOT NULL DEFAULT 0,
    baseline_predicted INT NOT NULL DEFAULT 0,
    UNIQUE (recorded_date, hour_of_day)
);

-- 7. Voice command audit log (Web Speech API + Omniroute AI)
CREATE TABLE IF NOT EXISTS public.voice_command_logs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    transcript TEXT NOT NULL,
    language TEXT NOT NULL DEFAULT 'ne-NP',
    parsed_intent JSONB NOT NULL DEFAULT '{}'::jsonb,
    model_used TEXT,
    executed BOOLEAN NOT NULL DEFAULT FALSE,
    reply_text TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 8. Surveillance events & unknown faces (pruned by 6h janitor)
CREATE TABLE IF NOT EXISTS public.surveillance_events (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    camera_id TEXT,
    event_type TEXT NOT NULL,
    person_label TEXT,
    ai_summary TEXT,
    snapshot_path TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_surveillance_events_created ON public.surveillance_events (created_at DESC);

CREATE TABLE IF NOT EXISTS public.pending_unknown_faces (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    image_path TEXT NOT NULL,
    camera_id TEXT,
    resolved BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Enable Row Level Security (service role bypasses RLS; backend connects via Postgres URI)
ALTER TABLE public.staff ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.worker_groups ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.worker_group_members ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.field_work_history ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.attendance_logs ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.camera_status ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.hourly_visitor_volume ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.voice_command_logs ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.surveillance_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.pending_unknown_faces ENABLE ROW LEVEL SECURITY;

-- Seed initial Sarita Grill Udhyog workshop data (idempotent)
INSERT INTO public.staff (id, name, role, status, camera_zone) VALUES
    ('t1', 'Ramesh Thapa', 'Senior Welder', 'floor', 'Main Bay'),
    ('t2', 'Bikash Rai', 'Fabricator', 'floor', 'Cutting Desk'),
    ('t3', 'Dipak Limbu', 'Installer', 'field', 'Field'),
    ('t4', 'Suman Karki', 'Welder', 'field', 'Field'),
    ('t5', 'Prakash Magar', 'Helper', 'floor', 'Main Bay'),
    ('t6', 'Nabin Tamang', 'Fabricator', 'floor', 'Gate Area')
ON CONFLICT (id) DO NOTHING;

INSERT INTO public.worker_groups (id, name) VALUES
    ('g1', 'Group A'),
    ('g2', 'Group B'),
    ('g3', 'Group C')
ON CONFLICT (id) DO NOTHING;

INSERT INTO public.worker_group_members (group_id, staff_id) VALUES
    ('g1', 't1'), ('g1', 't2'), ('g1', 't5'),
    ('g2', 't3'), ('g2', 't4'),
    ('g3', 't6'), ('g3', 't2')
ON CONFLICT DO NOTHING;

INSERT INTO public.camera_status (id, name, zone, online) VALUES
    ('cam1', 'Main Gate', 'Entry & Walk-ins', TRUE),
    ('cam2', 'Welding Bay', 'Workshop Floor', TRUE),
    ('cam3', 'Cutting Yard', 'Material & Steel', TRUE),
    ('cam4', 'Office & Counter', 'Reception', TRUE)
ON CONFLICT (id) DO NOTHING;
