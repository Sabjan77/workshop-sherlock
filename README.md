# Workshop Sherlock (Sarita Grill Udhyog)

Autonomous Rust CCTV surveillance, attendance, multi-technician auto-GPS field dispatch, peak visitor forecasting, and bilingual Nepali/English Omniroute voice command system for **Sarita Grill Udhyog** (Kanakai-3, Jhapa, Nepal).

## Architecture

- **Frontend (`static/index.html`)**: Single-file bilingual (`EN` / `नेपाली`) dashboard with Nepal Flag Day/Night theme, Easy View for quick shop-floor use, floating bottom-right Voice Assistant pop-out, double-click inline worker group renaming, automatic phonetic English <-> Nepali transliteration, and phone GPS field dispatch.
- **Rust Backend (`src/`)**:
  - `src/main.rs`: Axum REST API + static file server wired to Supabase PostgreSQL (`sqlx`).
  - `src/voice_service.rs`: Omniroute `/v1/chat/completions` bilingual voice intent parser with 120-second per-model cooldown fallback and deterministic offline backup.
  - `src/vlm_service.rs`: Hardened CCTV keyframe VLM activity summarizer with Omniroute 120s cooldown fallback, family-event exclusion, and 3-frame cap.
  - `src/whatsapp_service.rs`: Hardened WAHA WhatsApp client with exponential backoff, `Retry-After` handling, and automatic session self-healing.
  - `src/attendance_cron.rs`: 60-second `MissedTickBehavior::Skip` tick loop with 2-hour dead-man switch (paused for active field crews), Nepal 12-hour AM/PM formatting, and 6-hour disk/DB/WAHA janitor.
- **Database (`supabase/migrations/001_workshop_sherlock.sql`)**: Full Supabase PostgreSQL schema with Row Level Security enabled across `staff`, `worker_groups`, `worker_group_members`, `field_work_history`, `attendance_logs`, `camera_status`, `hourly_visitor_volume`, `voice_command_logs`, `surveillance_events`, and `pending_unknown_faces`.

## Quick Start

1. Copy `.env.example` to `.env` and fill in your Supabase `DATABASE_URL` and `OMNIROUTE_BASE_URL` / `OMNIROUTE_API_KEY`:
   ```bash
   cp .env.example .env
   ```
2. Run the Rust server:
   ```bash
   cargo run --release
   ```
3. Open `http://localhost:8080` in your browser (or via HTTPS/Tailscale on mobile for phone GPS & microphone permissions).

## Voice Command Flow

1. Browser Web Speech API (`ne-NP` or `en-US`) transcribes speech in real time.
2. Frontend posts transcript + optional phone GPS coordinates to `POST /api/voice/command`.
3. `src/voice_service.rs` calls your Omniroute endpoint (`/v1/chat/completions`) to extract structured JSON intent (`dispatch`, `return`, `rename_group`, `status_summary`).
4. `src/main.rs` updates Supabase PostgreSQL (`staff`, `attendance_logs`, `field_work_history`, `voice_command_logs`) and returns a spoken confirmation played via `window.speechSynthesis`.

© 2026 Sarita Grill Udhyog. All rights reserved.
