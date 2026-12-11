/// backup_manager.rs — Rust-side hourly backup tick handler.
///
/// Replaces the frontend SchedulerManager's `backup://tick` handler so that
/// scheduled backups are created and recorded in SQLite even when the WebKit
/// webview is throttled (window hidden in the system tray).
///
/// Called once per hour from the background tick task in lib.rs.
/// For each running server that has a backup schedule enabled, this module:
///   1. Creates the 7z archive via the existing backup commands.
///   2. Computes which TimeShift tiers are due (H/D/W/M).
///   3. Renames the archive to embed the tier suffix.
///   4. Inserts the record into SQLite.
///   5. Prunes old archives beyond each tier's keep-count.
///   6. Emits `backup://completed/{serverId}` so the UI can refresh.

use std::collections::HashMap;
use rusqlite::Connection;
use tauri::{AppHandle, Emitter, Manager};

use crate::db;
use crate::state::AppState;
use crate::state::rcon_pool::RconPool;

use super::backup::{
    create_server_backup_inner, backup_all_players_inner, create_player_backup_inner,
    rcon_save_world, rcon_broadcast, BackupRecord,
};
use super::utils::{fmt_size, tier_suffix};

// ---------------------------------------------------------------------------
// Map ID → ASA map path (matches ARK_MAPS in game-data.ts)
// ---------------------------------------------------------------------------

fn map_id_to_path(conn: &Connection, map_id: &str) -> String {
    if let Some(custom_path) = db::get_custom_map_path(conn, map_id) {
        return custom_path;
    }
    match map_id {
        "theisland"   => "TheIsland_WP",
        "thecenter"   => "TheCenter_WP",
        "ragnarok"    => "Ragnarok_WP",
        "valguero"    => "Valguero_WP",
        "scorched"    => "ScorchedEarth_WP",
        "aberration"  => "Aberration_WP",
        "extinction"  => "Extinction_WP",
        "astraeos"    => "Astraeos_WP",
        "lostcolony"  => "LostColony_WP",
        "genesis1"    => "Genesis_WP",
        "dragontopia" => "Dragontopia_WP",
        "genesis2"    => "Gen2_WP",
        "lostisland"  => "LostIsland_WP",
        "fjordur"     => "Fjordur_WP",
        "crystalisles"=> "CrystalIsles_WP",
        "amissa"      => "Amissa_WP",
        "svartalfheim"=> "Svartalfheim_WP",
        "clubark"     => "BobsMissions_WP",
        _             => "TheIsland_WP",
    }
    .to_string()
}

/// Real on-disk `SavedArks/{X}` subfolder name for a map, when it differs from
/// the launch/CLI map path returned by `map_id_to_path`. Club ARK (Bob's
/// Missions) is the one known built-in case: it launches as `BobsMissions_WP`
/// and its save files keep that `_WP` prefix, but ASA creates the folder
/// itself as just `SavedArks/BobsMissions/` (no `_WP`). User-added custom mod
/// maps have no such override — they always use `map_path` verbatim. Mirrors
/// `getSaveFolder`/`saveFolder` on `ArkMap` in game-data.ts — keep both in sync.
fn map_id_to_save_folder(conn: &Connection, map_id: &str) -> String {
    match map_id {
        "clubark" => "BobsMissions".to_string(),
        _         => map_id_to_path(conn, map_id),
    }
}

// ---------------------------------------------------------------------------
// Tier configuration
// ---------------------------------------------------------------------------

/// Tier priority order: most important first.
const TIERS: [(char, &str, u64); 4] = [
    ('M', "monthly",  30 * 24 * 3600),
    ('W', "weekly",    7 * 24 * 3600),
    ('D', "daily",         24 * 3600),
    ('H', "hourly",                0),
];

const TIER_DEFAULT_KEEP: [(char, u32); 4] = [
    ('M', 3),
    ('W', 4),
    ('D', 7),
    ('H', 24),
];

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TierCfg {
    enabled: bool,
    keep:    u32,
}

pub(crate) type TierConfig = HashMap<char, TierCfg>;

pub(crate) fn parse_tier_config(config_json: &str) -> TierConfig {
    let mut cfg = TierConfig::new();
    let v: serde_json::Value = serde_json::from_str(config_json).unwrap_or_default();

    // New unified format: { hourly: { enabled, keep }, daily: ..., weekly: ..., monthly: ... }
    for (tier_char, key, _) in &TIERS {
        if let Some(obj) = v.get(key) {
            let enabled = obj.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false);
            let default_keep = TIER_DEFAULT_KEEP.iter()
                .find(|(c, _)| c == tier_char)
                .map(|(_, k)| *k)
                .unwrap_or(24);
            let keep = obj.get("keep")
                .and_then(|k| k.as_u64())
                .map(|k| k as u32)
                .unwrap_or(default_keep);
            cfg.insert(*tier_char, TierCfg { enabled, keep });
        }
    }

    // Legacy single-tier format: { tier: "H", keep: 24 }
    if cfg.is_empty() {
        if let Some(tier_str) = v.get("tier").and_then(|t| t.as_str()) {
            let tier_char = tier_str.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('H');
            let default_keep = TIER_DEFAULT_KEEP.iter()
                .find(|(c, _)| *c == tier_char)
                .map(|(_, k)| *k)
                .unwrap_or(24);
            let keep = v.get("keep").and_then(|k| k.as_u64()).map(|k| k as u32).unwrap_or(default_keep);
            cfg.insert(tier_char, TierCfg { enabled: true, keep });
        }
    }

    cfg
}

pub(crate) fn tier_config_any_enabled(cfg: &TierConfig) -> bool {
    cfg.values().any(|c| c.enabled)
}

// ---------------------------------------------------------------------------
// Path helpers (mirrors computeRenamedPath from SchedulerManager.tsx)
// ---------------------------------------------------------------------------

/// Rename a backup file path to embed the new tier suffix.
/// "server-2024-01-15_10-00-00.7z"        → "server-2024-01-15_10-00-00-DH.7z"
/// "server-2024-01-15_10-00-00-H.7z" + "D,H" → "server-2024-01-15_10-00-00-DH.7z"
pub(crate) fn compute_renamed_path(file_path: &str, new_tiers: &str) -> String {
    let sep = if file_path.contains('\\') { '\\' } else { '/' };
    let last_sep = file_path.rfind(sep).map(|i| i + 1).unwrap_or(0);
    let dir  = &file_path[..last_sep];
    let fname = &file_path[last_sep..];

    if !fname.ends_with(".7z") {
        return file_path.to_string();
    }

    let stem = &fname[..fname.len() - 3]; // strip ".7z"

    // Strip existing tier suffix: if the last "-XXXX" segment is all tier chars, remove it.
    let base_stem = if let Some(hyphen) = stem.rfind('-') {
        let after = &stem[hyphen + 1..];
        if !after.is_empty() && after.chars().all(|c| matches!(c, 'M' | 'W' | 'D' | 'H')) {
            &stem[..hyphen]
        } else {
            stem
        }
    } else {
        stem
    };

    let new_suffix = tier_suffix(new_tiers);
    format!("{dir}{base_stem}{new_suffix}.7z")
}

/// Remove a single tier letter from a comma-separated tiers string.
pub(crate) fn remove_tier(tiers: &str, tier: char) -> String {
    tiers
        .split(',')
        .filter(|t| !t.trim().is_empty() && t.trim() != &tier.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Which enabled tiers are due now, given existing archives as (tiers,
/// created_at) pairs. Hourly is due on every tick; the others when their
/// interval has passed since the newest archive carrying that tier. Shared by
/// server/player backups and cluster backups.
pub(crate) fn compute_due_tiers(existing: &[(&str, &str)], cfg: &TierConfig) -> Vec<char> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut due = Vec::new();
    for (tier_char, _, threshold_secs) in &TIERS {
        if !cfg.get(tier_char).is_some_and(|c| c.enabled) { continue; }
        if *threshold_secs == 0 {
            due.push(*tier_char);
            continue;
        }
        let last_secs = existing.iter()
            .filter(|(tiers, _)| tiers.split(',').any(|t| t.trim() == tier_char.to_string()))
            .map(|(_, created)| db::iso_to_unix_secs(created))
            .max()
            .unwrap_or(0);
        if now_secs.saturating_sub(last_secs) >= *threshold_secs {
            due.push(*tier_char);
        }
    }
    due
}

/// Canonical tier string in M,W,D,H priority order.
pub(crate) fn tiers_string(due: &[char]) -> String {
    ['M', 'W', 'D', 'H'].iter()
        .filter(|c| due.contains(c))
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Keep count for a tier (configured, else the tier default).
pub(crate) fn tier_keep(cfg: &TierConfig, tier: char) -> u32 {
    cfg.get(&tier)
        .map(|c| c.keep)
        .unwrap_or_else(|| TIER_DEFAULT_KEEP.iter().find(|(c, _)| *c == tier).map(|(_, k)| *k).unwrap_or(24))
}

// ---------------------------------------------------------------------------
// Core backup-record handler (handles one archive: tier assignment + DB + prune)
// ---------------------------------------------------------------------------

/// Determine which tiers are due for `rec`, rename the file, insert into DB, and prune.
/// `eos_id = None` for server backups, `Some(id)` for player backups.
fn handle_backup_record(
    conn: &rusqlite::Connection,
    rec: &BackupRecord,
    cfg: &TierConfig,
    backup_type: &str,
    eos_id: Option<&str>,
) {
    let all_backups = db::get_server_backups_by_type(conn, &rec.server_id, backup_type);

    // For player backups, only consider backups for this specific player.
    let relevant: Vec<(&str, &str)> = all_backups.iter()
        .filter(|b| eos_id.map_or(true, |id| b.player_eosid.as_deref() == Some(id)))
        .map(|b| (b.tiers.as_str(), b.created_at.as_str()))
        .collect();

    let due_tiers = compute_due_tiers(&relevant, cfg);

    if due_tiers.is_empty() {
        // No tier is due — discard the archive.
        let _ = std::fs::remove_file(&rec.file_path);
        return;
    }

    let tiers_string = tiers_string(&due_tiers);

    // Rename file to include tier suffix.
    let renamed_path = compute_renamed_path(&rec.file_path, &tiers_string);
    if renamed_path != rec.file_path {
        let _ = std::fs::rename(&rec.file_path, &renamed_path);
    }

    // Insert into DB.
    let _ = db::insert_backup(conn, &db::BackupInsert {
        id:              &rec.id,
        server_id:       &rec.server_id,
        file_path:       &renamed_path,
        file_size_bytes: rec.file_size_bytes,
        map_id:          &rec.map_id,
        triggered_by:    &rec.triggered_by,
        created_at:      &rec.created_at,
        backup_type,
        tiers:           &tiers_string,
        player_eosid:    eos_id,
        player_name:     rec.player_name.as_deref(),
    });

    // Prune each due tier.
    for tier_char in &due_tiers {
        prune_by_tier(conn, &rec.server_id, backup_type, *tier_char, tier_keep(cfg, *tier_char), eos_id);
    }
}

/// Remove excess archives for a tier, keeping at most `keep_count`.
fn prune_by_tier(
    conn: &rusqlite::Connection,
    server_id: &str,
    backup_type: &str,
    tier: char,
    keep_count: u32,
    eos_id: Option<&str>,
) {
    let all = db::get_server_backups_by_type(conn, server_id, backup_type);
    let tier_str = tier.to_string();

    let with_tier: Vec<&db::BackupRow> = all.iter()
        .filter(|b| {
            if !b.tiers.split(',').any(|t| t.trim() == tier_str) { return false; }
            if let Some(id) = eos_id {
                b.player_eosid.as_deref() == Some(id)
            } else {
                true
            }
        })
        .collect();

    if with_tier.len() <= keep_count as usize {
        return;
    }

    // `with_tier` is already sorted oldest-first (ORDER BY created_at ASC in query).
    let excess_count = with_tier.len() - keep_count as usize;
    for b in with_tier.iter().take(excess_count) {
        let new_tiers = remove_tier(&b.tiers, tier);
        if new_tiers.is_empty() {
            // Last tier — delete file and record.
            let _ = std::fs::remove_file(&b.file_path);
            let _ = db::delete_backup_record(conn, &b.id);
        } else {
            // Still has other tiers — rename and update DB.
            let new_path = compute_renamed_path(&b.file_path, &new_tiers);
            if new_path != b.file_path {
                let _ = std::fs::rename(&b.file_path, &new_path);
                let _ = db::update_backup_file_path(conn, &b.id, &new_path);
            }
            let _ = db::update_backup_tiers(conn, &b.id, &new_tiers);
        }
    }
}

// ---------------------------------------------------------------------------
// Main entry point: execute_tick
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Login backup handler — called from log_manager when a player login is detected
// ---------------------------------------------------------------------------

/// Called from the log watcher when a player login line is detected.
/// Records the player_connections row and, if login backups are configured,
/// creates an archive and prunes old ones — all without touching the webview.
pub async fn handle_player_login(app: &AppHandle, server_id: &str, eos_id: &str, ip: &str) {
    let db_path = {
        let state = app.state::<AppState>();
        match state.get_db_path() {
            Some(p) => p,
            None => return,
        }
    };

    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[backup_manager] handle_player_login: DB open failed: {e}");
            return;
        }
    };

    // Always record the connection, regardless of backup settings.
    let _ = db::insert_player_connection(&conn, server_id, eos_id, ip);

    // Check if login backups are enabled for this server.
    let keep_str = db::get_app_setting(&conn, &format!("login_backup_keep_{server_id}"));
    let keep: usize = keep_str
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if keep == 0 {
        return;
    }

    // Look up server info needed to create the archive.
    let server = match db::get_server(&conn, server_id) {
        Some(s) => s,
        None => {
            eprintln!("[backup_manager] handle_player_login: server {server_id} not found");
            return;
        }
    };

    let backup_dir = match db::get_app_setting(&conn, "backup_dir") {
        Some(d) if !d.is_empty() => d,
        _ => return,
    };

    let save_folder = map_id_to_save_folder(&conn, &server.map_id);

    // Create the archive (eos_id used as player_name for the filename).
    let rec = match create_player_backup_inner(
        app,
        server_id,
        &server.name,
        &server.install_path,
        &save_folder,
        &server.map_id,
        &backup_dir,
        eos_id,
        eos_id,
        "login",
        "",
    ).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[backup_manager] Login backup failed for {eos_id}@{server_id}: {e}");
            return;
        }
    };

    // Insert into DB.
    let _ = db::insert_backup(&conn, &db::BackupInsert {
        id:              &rec.id,
        server_id,
        file_path:       &rec.file_path,
        file_size_bytes: rec.file_size_bytes,
        map_id:          &rec.map_id,
        triggered_by:    "login",
        created_at:      &rec.created_at,
        backup_type:     "player",
        tiers:           "",
        player_eosid:    Some(eos_id),
        player_name:     Some(eos_id),
    });

    // Prune: keep at most `keep` login backups for this player.
    let existing = db::get_player_login_backups(&conn, server_id, eos_id);
    if existing.len() > keep {
        let excess = existing.len() - keep;
        for b in existing.iter().take(excess) {
            let _ = std::fs::remove_file(&b.file_path);
            let _ = db::delete_backup_record(&conn, &b.id);
        }
    }
}

// ---------------------------------------------------------------------------

/// Called from lib.rs once per hour at each :00:00 boundary.
/// Handles all scheduled backup logic entirely in Rust so it works even when
/// the WebKit webview is throttled in the system tray.
pub async fn execute_tick(app: &AppHandle) {
    let db_path = {
        let state = app.state::<AppState>();
        match state.get_db_path() {
            Some(p) => p,
            None => {
                // DB not initialized yet (setup not complete) — skip tick.
                return;
            }
        }
    };

    let running_ids: Vec<String> = {
        let state = app.state::<AppState>();
        let ids: Vec<String> = state.running_servers.lock().unwrap().keys().cloned().collect();
        ids
    };

    if running_ids.is_empty() {
        return;
    }

    let conn = match db::open(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[backup_manager] Failed to open DB: {e}");
            return;
        }
    };

    let backup_dir = match db::get_app_setting(&conn, "backup_dir") {
        Some(d) if !d.is_empty() => d,
        _ => {
            eprintln!("[backup_manager] backup_dir not configured — skipping tick");
            return;
        }
    };

    let base_dir = db::get_app_setting(&conn, "base_dir").unwrap_or_default();

    let servers = db::get_servers(&conn);
    let pool = app.state::<RconPool>();

    // (server, deferred) — a server busy with a restart/update/stop when its
    // turn comes is pushed to the back of the queue instead of being skipped
    // until next hour, so every other server's backup goes ahead first and
    // the busy one is backed up as soon as that operation finishes.
    let mut queue: std::collections::VecDeque<(&db::ServerRow, bool)> = servers.iter()
        .filter(|s| running_ids.contains(&s.id))
        .map(|s| (s, false))
        .collect();

    while let Some((server, deferred)) = queue.pop_front() {
        // Reading a server's files while a restart/update is overwriting them
        // could produce a silently incomplete archive, so the lock is held
        // for the rest of this iteration.
        let app_state = app.state::<AppState>();
        let _lock = if deferred {
            let guard = app_state.lock_server(&server.id).await;
            // Whatever we waited on may have stopped or restarted the server —
            // only back up one that's still fully up (a fresh boot after an
            // update gets its backup on the next hourly tick).
            let still_up = app_state.running_servers.lock().unwrap()
                .get(&server.id)
                .is_some_and(|rs| rs.confirmed_running);
            if !still_up {
                eprintln!("[backup_manager] Skipping backup for {} — no longer running after waiting", server.id);
                continue;
            }
            guard
        } else {
            match app_state.try_lock_server(&server.id) {
                Some(guard) => guard,
                None => {
                    eprintln!("[backup_manager] Deferring backup for {} — another operation is in progress", server.id);
                    queue.push_back((server, true));
                    continue;
                }
            }
        };

        let schedules = db::get_server_schedules(&conn, &server.id);
        let map_path = map_id_to_path(&conn, &server.map_id);
        let save_folder = map_id_to_save_folder(&conn, &server.map_id);

        // Parse both schedule configs up front so we can decide whether a
        // world save is needed before starting either backup.
        let server_cfg = schedules.iter()
            .find(|s| s.schedule_type == "backup_server" && s.enabled == 1)
            .map(|s| parse_tier_config(&s.config_json));
        let player_cfg = schedules.iter()
            .find(|s| s.schedule_type == "backup_player" && s.enabled == 1)
            .map(|s| parse_tier_config(&s.config_json));

        let server_active = server_cfg.as_ref().map_or(false, tier_config_any_enabled);
        let player_active = player_cfg.as_ref().map_or(false, tier_config_any_enabled);

        // ── Single world save for the whole tick ───────────────────────────
        // Issue SaveWorld once if any backup type is going to run, so both
        // server and player backups read from the same flushed on-disk state.
        if server_active || player_active {
            // Send pre-backup broadcast if configured
            if let Some(ref msg) = server.backup_broadcast_message {
                if !msg.is_empty() {
                    rcon_broadcast(&pool, &server.id, msg).await;
                }
            }
            let _ = rcon_save_world(&pool, &server.id).await;
            // ASA confirms SaveWorld via RCON before all file I/O is done;
            // wait for atomic writes (delete → rename) to settle.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }

        // ── Server backup ──────────────────────────────────────────────────
        let server_outcome: Option<Result<String, String>> = if server_active {
            if let Some(cfg) = server_cfg {
                match create_server_backup_inner(
                    app,
                    &server.id,
                    &server.name,
                    &server.install_path,
                    &map_path,
                    &save_folder,
                    &server.map_id,
                    &backup_dir,
                    "schedule",
                    "",      // tier assigned after tier computation
                    &pool,
                    true,    // world save already done above
                    &base_dir,
                ).await {
                    Ok(rec) => {
                        handle_backup_record(&conn, &rec, &cfg, "server", None);
                        Some(Ok(fmt_size(rec.file_size_bytes)))
                    }
                    Err(e) => {
                        eprintln!("[backup_manager] Server backup failed for {}: {e}", server.name);
                        Some(Err(e))
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // ── Player backup ──────────────────────────────────────────────────
        let player_outcome: Option<Result<usize, String>> = if player_active {
            if let Some(cfg) = player_cfg {
                match backup_all_players_inner(
                    app,
                    &server.id,
                    &server.name,
                    &server.install_path,
                    &save_folder,
                    &server.map_id,
                    &backup_dir,
                    "schedule",
                ).await {
                    Ok(recs) => {
                        let count = recs.len();
                        for rec in &recs {
                            let eos_id = rec.player_eosid.as_deref();
                            handle_backup_record(&conn, rec, &cfg, "player", eos_id);
                        }
                        Some(Ok(count))
                    }
                    Err(e) => {
                        eprintln!("[backup_manager] Player backup failed for {}: {e}", server.name);
                        Some(Err(e))
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // ── Consolidated notification ──────────────────────────────────────
        // One notification per server per tick regardless of how many backup
        // types ran. Titles are specific when only one type ran; generic when
        // both ran so the body can carry the combined detail.
        let sname = &server.name;
        let notification: Option<(&str, &str, String, &str)> = match (&server_outcome, &player_outcome) {
            // Both ran — both succeeded
            (Some(Ok(size)), Some(Ok(count))) if *count > 0 => Some((
                "backup_completed", "Server & Player Backup",
                format!("{sname} — server backup: {size} · {count} players"),
                "success",
            )),
            // Both ran — server ok, players ran but 0 profiles found
            (Some(Ok(size)), Some(Ok(_))) => Some((
                "backup_completed", "Server Backup",
                format!("{sname} — server backup complete ({size})"),
                "success",
            )),
            // Both ran — server ok, players failed
            (Some(Ok(size)), Some(Err(pe))) => Some((
                "backup_failed", "Backup Partially Failed",
                format!("{sname} — server backup: {size} · player backup failed: {pe}"),
                "error",
            )),
            // Both ran — server failed, players ok
            (Some(Err(se)), Some(Ok(count))) if *count > 0 => Some((
                "backup_failed", "Backup Partially Failed",
                format!("{sname} — server backup failed: {se} · {count} player backups complete"),
                "error",
            )),
            // Both ran — server failed, 0 players
            (Some(Err(se)), Some(Ok(_))) => Some((
                "backup_failed", "Server Backup Failed",
                format!("{sname} — server backup failed: {se}"),
                "error",
            )),
            // Both ran — both failed
            (Some(Err(se)), Some(Err(pe))) => Some((
                "backup_failed", "Backup Failed",
                format!("{sname} — server backup failed: {se} · player backup failed: {pe}"),
                "error",
            )),
            // Server only
            (Some(Ok(size)), None) => Some((
                "backup_completed", "Server Backup",
                format!("{sname} — server backup complete ({size})"),
                "success",
            )),
            (Some(Err(se)), None) => Some((
                "backup_failed", "Server Backup Failed",
                format!("{sname} — server backup failed: {se}"),
                "error",
            )),
            // Player only
            (None, Some(Ok(count))) if *count > 0 => Some((
                "backup_completed", "Player Backup",
                format!("{sname} — {count} player backups complete"),
                "success",
            )),
            (None, Some(Err(pe))) => Some((
                "backup_failed", "Player Backup Failed",
                format!("{sname} — player backup failed: {pe}"),
                "error",
            )),
            // Player only with 0 profiles, or nothing ran
            _ => None,
        };

        if let Some((event_type, title, body, severity)) = notification {
            crate::commands::notifications::dispatch_notification(
                app, event_type, Some(&server.id), &server.name,
                title, &body, severity,
            ).await;
        }

        // Single UI-refresh event whenever any backup was attempted for this server.
        if server_outcome.is_some() || player_outcome.is_some() {
            let _ = app.emit(
                &format!("backup://completed/{}", server.id),
                serde_json::json!({ "serverId": server.id }),
            );
        }
    }

    // ── Cluster backups (shared transfer data) ─────────────────────────────
    crate::commands::cluster_backup::backup_clusters_tick(app, &db_path, &base_dir, &backup_dir, &running_ids).await;
}
