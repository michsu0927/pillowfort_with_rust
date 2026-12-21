//! 星際牛仔 777 server.
//!
//! Public listener: game API + static frontend.
//! Admin listener: loopback only (ADMIN_BIND), credit top-up via curl.
//! DB: SQLite by default, PostgreSQL by changing DATABASE_URL (sqlx Any).

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use slot_core::{RtpConfig, SpinOutcome, BET_STEPS, REFILL_AMOUNT, STARTING_CREDITS};
use sqlx::{AnyPool, Row};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;
use tower_http::services::ServeDir;
use uuid::Uuid;

const SESSION_COOKIE: &str = "cowboy_session";
const REFILL_COOLDOWN_SECS: i64 = 60;
const ADMIN_CREDIT_CAP: i64 = 1_000_000;
/// Per-IP limits (sliding 60s window). Session creation is the abuse vector
/// for disk growth (each anonymous player appends events), so it is tight;
/// spins get headroom for shared NATs on top of the per-player 300ms limit.
const SESSION_PER_IP_PER_MIN: usize = 10;
const SPIN_PER_IP_PER_MIN: usize = 120;

#[derive(Clone)]
struct AppState {
    pool: AnyPool,
    is_postgres: bool,
    config: RtpConfig,
    /// Serializes settlement in this process. Correct for a single instance;
    /// multi-instance needs the PG row lock path (already used when PG).
    settle_lock: Arc<Mutex<()>>,
    last_spin: Arc<Mutex<HashMap<String, Instant>>>,
    /// (bucket, ip) -> request instants in the last minute.
    ip_hits: Arc<Mutex<HashMap<(&'static str, IpAddr), VecDeque<Instant>>>>,
    /// Only trust X-Forwarded-For / X-Real-IP when TRUST_PROXY=1 (i.e. the
    /// server sits behind our own nginx/Cloudflare). Otherwise any client
    /// could spoof the header and rotate fake IPs past the limiter.
    trust_proxy: bool,
    /// Frontend directory (WEB_DIR); replay GIF assets live under assets/.
    web_dir: std::path::PathBuf,
    /// Replay GIF cache directory (REPLAY_CACHE_DIR, default data/replays).
    replay_cache_dir: std::path::PathBuf,
    admin_token: Option<String>,
}

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn new_request_id() -> String {
    Uuid::now_v7().to_string()
}

fn valid_uuid(s: &str) -> bool {
    Uuid::parse_str(s).is_ok()
}

/// request_id middleware: every request gets one. Frontend bet requests
/// generate it (crypto.randomUUID) and send X-Request-Id; when missing or
/// malformed (e.g. curl) the server generates a UUIDv7. The id is echoed in
/// the response header and stored in logs/events.
async fn request_id_mw(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let incoming = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| valid_uuid(s))
        .map(|s| s.to_string());
    let request_id = incoming.unwrap_or_else(new_request_id);
    req.headers_mut().insert(
        "x-request-id",
        HeaderValue::from_str(&request_id).unwrap(),
    );
    let mut resp = next.run(req).await;
    resp.headers_mut().insert(
        "x-request-id",
        HeaderValue::from_str(&request_id).unwrap(),
    );
    resp
}

/// Cache policy: without an explicit header browsers fall back to heuristic
/// caching and players can stay stuck on an old index.html after a deploy.
/// HTML must revalidate every load; static assets (unhashed filenames) get a
/// day; API responses are never stored.
async fn cache_control_mw(req: Request<axum::body::Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;
    let value = if path.starts_with("/api/") || path.starts_with("/internal/") {
        "no-store"
    } else if path == "/" || path.ends_with(".html") {
        "no-cache"
    } else {
        "public, max-age=86400"
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    resp
}

fn request_id_of(headers: &HeaderMap) -> String {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(new_request_id)
}

fn err(status: StatusCode, code: &str, request_id: &str) -> Response {
    (
        status,
        Json(json!({ "error": code, "request_id": request_id })),
    )
        .into_response()
}

// ---------- DB schema (portable SQLite / PostgreSQL) ----------

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS players (
        id TEXT PRIMARY KEY,
        created_at BIGINT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS sessions (
        token_hash TEXT PRIMARY KEY,
        player_id TEXT NOT NULL,
        created_at BIGINT NOT NULL,
        expires_at BIGINT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS player_state (
        player_id TEXT PRIMARY KEY,
        credits BIGINT NOT NULL,
        surge_charge BIGINT NOT NULL,
        best_win BIGINT NOT NULL,
        total_spins BIGINT NOT NULL,
        next_seq BIGINT NOT NULL,
        last_refill_at BIGINT NOT NULL DEFAULT 0,
        version BIGINT NOT NULL DEFAULT 0
    )",
    "CREATE TABLE IF NOT EXISTS domain_events (
        event_id TEXT PRIMARY KEY,
        player_id TEXT NOT NULL,
        player_seq BIGINT NOT NULL,
        event_type TEXT NOT NULL,
        schema_version BIGINT NOT NULL,
        config_version BIGINT NOT NULL,
        request_id TEXT NOT NULL,
        idempotency_key TEXT,
        payload_json TEXT NOT NULL,
        prev_hash TEXT NOT NULL,
        event_hash TEXT NOT NULL,
        created_at BIGINT NOT NULL,
        UNIQUE (player_id, player_seq)
    )",
    "CREATE TABLE IF NOT EXISTS spin_requests (
        player_id TEXT NOT NULL,
        idempotency_key TEXT NOT NULL,
        request_id TEXT NOT NULL,
        event_id TEXT NOT NULL,
        response_json TEXT NOT NULL,
        PRIMARY KEY (player_id, idempotency_key)
    )",
    "CREATE TABLE IF NOT EXISTS rng_secrets (
        event_id TEXT PRIMARY KEY,
        seed_hex TEXT NOT NULL,
        algorithm_version TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS config_versions (
        version BIGINT PRIMARY KEY,
        config_json TEXT NOT NULL,
        config_hash TEXT NOT NULL,
        effective_from BIGINT NOT NULL
    )",
];

async fn init_db(pool: &AnyPool, is_postgres: bool, config: &RtpConfig) -> Result<(), sqlx::Error> {
    if !is_postgres {
        for pragma in [
            "PRAGMA journal_mode=WAL",
            "PRAGMA busy_timeout=5000",
            "PRAGMA foreign_keys=ON",
        ] {
            sqlx::query(pragma).execute(pool).await.ok();
        }
    }
    for stmt in SCHEMA {
        sqlx::query(stmt).execute(pool).await?;
    }
    let config_json = serde_json::to_string(config).unwrap();
    sqlx::query(
        "INSERT INTO config_versions (version, config_json, config_hash, effective_from)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (version) DO NOTHING",
    )
    .bind(config.version)
    .bind(&config_json)
    .bind(sha256_hex(config_json.as_bytes()))
    .bind(now_unix())
    .execute(pool)
    .await?;
    Ok(())
}

// ---------- domain events ----------

struct PlayerStateRow {
    credits: i64,
    surge_charge: i64,
    best_win: i64,
    total_spins: i64,
    next_seq: i64,
    last_refill_at: i64,
}

/// Append an event inside an open transaction and return (event_id, hash).
/// Hash chain is per player: event_hash = SHA256(prev_hash || payload_json).
#[allow(clippy::too_many_arguments)]
async fn append_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    player_id: &str,
    player_seq: i64,
    event_type: &str,
    config_version: i64,
    request_id: &str,
    idempotency_key: Option<&str>,
    payload: &Value,
) -> Result<(String, String), sqlx::Error> {
    let prev_hash: String = sqlx::query(
        "SELECT event_hash FROM domain_events WHERE player_id = ? ORDER BY player_seq DESC LIMIT 1",
    )
    .bind(player_id)
    .fetch_optional(&mut **tx)
    .await?
    .map(|r| r.get::<String, _>("event_hash"))
    .unwrap_or_else(|| "GENESIS".to_string());

    let event_id = Uuid::now_v7().to_string();
    let payload_json = serde_json::to_string(payload).unwrap();
    let event_hash = sha256_hex(format!("{prev_hash}|{payload_json}").as_bytes());

    sqlx::query(
        "INSERT INTO domain_events
         (event_id, player_id, player_seq, event_type, schema_version, config_version,
          request_id, idempotency_key, payload_json, prev_hash, event_hash, created_at)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&event_id)
    .bind(player_id)
    .bind(player_seq)
    .bind(event_type)
    .bind(config_version)
    .bind(request_id)
    .bind(idempotency_key)
    .bind(&payload_json)
    .bind(&prev_hash)
    .bind(&event_hash)
    .bind(now_unix())
    .execute(&mut **tx)
    .await?;
    Ok((event_id, event_hash))
}

async fn load_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    player_id: &str,
    is_postgres: bool,
) -> Result<Option<PlayerStateRow>, sqlx::Error> {
    let sql = if is_postgres {
        "SELECT credits, surge_charge, best_win, total_spins, next_seq, last_refill_at
         FROM player_state WHERE player_id = ? FOR UPDATE"
    } else {
        "SELECT credits, surge_charge, best_win, total_spins, next_seq, last_refill_at
         FROM player_state WHERE player_id = ?"
    };
    let row = sqlx::query(sql)
        .bind(player_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(|r| PlayerStateRow {
        credits: r.get("credits"),
        surge_charge: r.get("surge_charge"),
        best_win: r.get("best_win"),
        total_spins: r.get("total_spins"),
        next_seq: r.get("next_seq"),
        last_refill_at: r.get("last_refill_at"),
    }))
}

async fn save_state_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    player_id: &str,
    st: &PlayerStateRow,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE player_state
         SET credits = ?, surge_charge = ?, best_win = ?, total_spins = ?,
             next_seq = ?, last_refill_at = ?, version = version + 1
         WHERE player_id = ?",
    )
    .bind(st.credits)
    .bind(st.surge_charge)
    .bind(st.best_win)
    .bind(st.total_spins)
    .bind(st.next_seq)
    .bind(st.last_refill_at)
    .bind(player_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ---------- sessions (anonymous) ----------

fn session_token_from(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{SESSION_COOKIE}=")) {
            return Some(v.to_string());
        }
    }
    None
}

async fn player_for_session(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let token = session_token_from(headers)?;
    let row = sqlx::query(
        "SELECT player_id FROM sessions WHERE token_hash = ? AND expires_at > ?",
    )
    .bind(sha256_hex(token.as_bytes()))
    .bind(now_unix())
    .fetch_optional(&state.pool)
    .await
    .ok()??;
    Some(row.get("player_id"))
}

/// Create an anonymous player + session. Returns (player_id, set-cookie value).
async fn create_anonymous_player(
    state: &AppState,
    request_id: &str,
) -> Result<(String, String), sqlx::Error> {
    let player_id = Uuid::now_v7().to_string();
    let mut token_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    let now = now_unix();

    let mut tx = state.pool.begin().await?;
    sqlx::query("INSERT INTO players (id, created_at) VALUES (?, ?)")
        .bind(&player_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO player_state
         (player_id, credits, surge_charge, best_win, total_spins, next_seq, last_refill_at, version)
         VALUES (?, ?, 25, 0, 0, 2, 0, 0)",
    )
    .bind(&player_id)
    .bind(STARTING_CREDITS)
    .execute(&mut *tx)
    .await?;
    append_event(
        &mut tx,
        &player_id,
        1,
        "PlayerCreated",
        state.config.version,
        request_id,
        None,
        &json!({
            "type": "PlayerCreated",
            "player_id": player_id,
            "starting_credits": STARTING_CREDITS,
            "balance_after": STARTING_CREDITS,
            "surge_charge_after": 25,
        }),
    )
    .await?;
    sqlx::query(
        "INSERT INTO sessions (token_hash, player_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(sha256_hex(token.as_bytes()))
    .bind(&player_id)
    .bind(now)
    .bind(now + 180 * 24 * 3600)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let cookie = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
        180 * 24 * 3600
    );
    Ok((player_id, cookie))
}

async fn state_json(state: &AppState, player_id: &str) -> Value {
    let row = sqlx::query(
        "SELECT credits, surge_charge, best_win, total_spins FROM player_state WHERE player_id = ?",
    )
    .bind(player_id)
    .fetch_one(&state.pool)
    .await
    .unwrap();
    json!({
        "player_id": player_id,
        "credits": row.get::<i64, _>("credits"),
        "surge_charge": row.get::<i64, _>("surge_charge"),
        "best_win": row.get::<i64, _>("best_win"),
        "total_spins": row.get::<i64, _>("total_spins"),
        "bet_steps": BET_STEPS,
        "config_version": state.config.version,
    })
}

// ---------- public API ----------

fn client_ip(state: &AppState, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if state.trust_proxy {
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
        {
            return ip;
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
        {
            return ip;
        }
    }
    peer.ip()
}

/// Sliding-window per-IP limiter. Returns false when over the limit.
async fn ip_allowed(state: &AppState, bucket: &'static str, ip: IpAddr, max: usize) -> bool {
    let now = Instant::now();
    let mut hits = state.ip_hits.lock().await;
    // Opportunistic cleanup so the map cannot grow unboundedly.
    if hits.len() > 10_000 {
        hits.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60)));
    }
    let q = hits.entry((bucket, ip)).or_default();
    while q.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
        q.pop_front();
    }
    if q.len() >= max {
        return false;
    }
    q.push_back(now);
    true
}

async fn post_session(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id_of(&headers);
    if let Some(player_id) = player_for_session(&state, &headers).await {
        let mut body = state_json(&state, &player_id).await;
        body["request_id"] = json!(request_id);
        return Json(body).into_response();
    }
    // Only new-player creation is limited; existing sessions above are free.
    let ip = client_ip(&state, &headers, peer);
    if !ip_allowed(&state, "session", ip, SESSION_PER_IP_PER_MIN).await {
        return err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &request_id);
    }
    match create_anonymous_player(&state, &request_id).await {
        Ok((player_id, cookie)) => {
            let mut body = state_json(&state, &player_id).await;
            body["request_id"] = json!(request_id);
            let mut resp = Json(body).into_response();
            resp.headers_mut()
                .insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
            resp
        }
        Err(e) => {
            tracing::error!(%request_id, error = %e, "create session failed");
            err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id)
        }
    }
}

async fn get_state(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let request_id = request_id_of(&headers);
    match player_for_session(&state, &headers).await {
        Some(player_id) => {
            let mut body = state_json(&state, &player_id).await;
            body["request_id"] = json!(request_id);
            Json(body).into_response()
        }
        None => err(StatusCode::UNAUTHORIZED, "session_expired", &request_id),
    }
}

#[derive(Deserialize)]
struct SpinRequest {
    bet: i64,
    /// Frontend bet requests must generate this (crypto.randomUUID) and
    /// reuse it on retry; it doubles as the idempotency key.
    request_id: Option<String>,
    idempotency_key: Option<String>,
}

#[derive(Serialize)]
struct SpinResponse {
    request_id: String,
    event_id: String,
    player_id: String,
    bet: i64,
    outcome: SpinOutcome,
    balance_before: i64,
    balance_after: i64,
}

async fn post_spin(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<SpinRequest>,
) -> Response {
    // Frontend bet request_id wins; header is the fallback; server generates
    // one only when both are missing/invalid.
    let request_id = req
        .request_id
        .clone()
        .filter(|s| valid_uuid(s))
        .unwrap_or_else(|| request_id_of(&headers));
    let idempotency_key = req
        .idempotency_key
        .clone()
        .filter(|s| valid_uuid(s))
        .unwrap_or_else(|| request_id.clone());

    let Some(player_id) = player_for_session(&state, &headers).await else {
        return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id);
    };
    if !BET_STEPS.contains(&req.bet) {
        return err(StatusCode::BAD_REQUEST, "invalid_bet", &request_id);
    }
    let _guard = state.settle_lock.lock().await;

    // Idempotent replay of an already-settled spin.
    if let Ok(Some(row)) = sqlx::query(
        "SELECT response_json FROM spin_requests WHERE player_id = ? AND idempotency_key = ?",
    )
    .bind(&player_id)
    .bind(&idempotency_key)
    .fetch_optional(&state.pool)
    .await
    {
        let stored: Value =
            serde_json::from_str(&row.get::<String, _>("response_json")).unwrap_or(json!({}));
        return Json(stored).into_response();
    }

    // Rate limit only new spins; idempotent retries above are exempt so a
    // frontend retry after a network failure is never blocked.
    let ip = client_ip(&state, &headers, peer);
    if !ip_allowed(&state, "spin", ip, SPIN_PER_IP_PER_MIN).await {
        return err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &request_id);
    }
    {
        let mut last = state.last_spin.lock().await;
        if let Some(t) = last.get(&player_id) {
            if t.elapsed() < Duration::from_millis(300) {
                return err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &request_id);
            }
        }
        last.insert(player_id.clone(), Instant::now());
    }

    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(%request_id, error = %e, "begin tx failed");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
        }
    };
    let st = match load_state_tx(&mut tx, &player_id, state.is_postgres).await {
        Ok(Some(st)) => st,
        _ => return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id),
    };
    if st.credits < req.bet {
        return err(StatusCode::BAD_REQUEST, "insufficient_credits", &request_id);
    }

    let mut seed = [0u8; 32];
    rand::rng().fill_bytes(&mut seed);
    let outcome = slot_core::spin_from_seed(&state.config, req.bet, st.surge_charge, seed);

    let balance_before = st.credits;
    let balance_after = balance_before - req.bet + outcome.final_total_win;
    let seq = st.next_seq;

    let payload = json!({
        "type": "SpinSettled",
        "player_id": player_id,
        "player_seq": seq,
        "request_id": request_id,
        "idempotency_key": idempotency_key,
        "config_version": state.config.version,
        "bet": req.bet,
        "outcome": outcome,
        "balance_before": balance_before,
        "balance_after": balance_after,
    });

    let (event_id, _hash) = match append_event(
        &mut tx,
        &player_id,
        seq,
        "SpinSettled",
        state.config.version,
        &request_id,
        Some(&idempotency_key),
        &payload,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(%request_id, error = %e, "append event failed");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
        }
    };

    if let Err(e) = sqlx::query(
        "INSERT INTO rng_secrets (event_id, seed_hex, algorithm_version) VALUES (?, ?, ?)",
    )
    .bind(&event_id)
    .bind(hex::encode(seed))
    .bind(slot_core::RNG_ALGORITHM_VERSION)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(%request_id, error = %e, "store seed failed");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }

    let new_state = PlayerStateRow {
        credits: balance_after,
        surge_charge: outcome.surge_charge_after,
        best_win: st.best_win.max(outcome.final_total_win),
        total_spins: st.total_spins + 1,
        next_seq: seq + 1,
        last_refill_at: st.last_refill_at,
    };
    if let Err(e) = save_state_tx(&mut tx, &player_id, &new_state).await {
        tracing::error!(%request_id, error = %e, "save state failed");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }

    let response = SpinResponse {
        request_id: request_id.clone(),
        event_id: event_id.clone(),
        player_id: player_id.clone(),
        bet: req.bet,
        outcome,
        balance_before,
        balance_after,
    };
    let response_json = serde_json::to_string(&response).unwrap();
    if let Err(e) = sqlx::query(
        "INSERT INTO spin_requests (player_id, idempotency_key, request_id, event_id, response_json)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&player_id)
    .bind(&idempotency_key)
    .bind(&request_id)
    .bind(&event_id)
    .bind(&response_json)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(%request_id, error = %e, "store idempotency failed");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }

    if let Err(e) = tx.commit().await {
        tracing::error!(%request_id, error = %e, "commit failed");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }

    tracing::info!(
        %request_id, %player_id, %event_id, bet = req.bet,
        win = response.outcome.final_total_win, balance_after, "spin settled"
    );
    Json(response).into_response()
}

#[derive(Deserialize)]
struct RefillRequest {
    request_id: Option<String>,
}

async fn post_refill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RefillRequest>,
) -> Response {
    let request_id = req
        .request_id
        .filter(|s| valid_uuid(s))
        .unwrap_or_else(|| request_id_of(&headers));
    let Some(player_id) = player_for_session(&state, &headers).await else {
        return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id);
    };
    let _guard = state.settle_lock.lock().await;
    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id),
    };
    let st = match load_state_tx(&mut tx, &player_id, state.is_postgres).await {
        Ok(Some(st)) => st,
        _ => return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id),
    };
    if st.credits >= BET_STEPS[0] {
        return err(StatusCode::BAD_REQUEST, "refill_not_needed", &request_id);
    }
    if now_unix() - st.last_refill_at < REFILL_COOLDOWN_SECS {
        return err(StatusCode::TOO_MANY_REQUESTS, "refill_cooldown", &request_id);
    }
    let seq = st.next_seq;
    let balance_after = st.credits + REFILL_AMOUNT;
    let payload = json!({
        "type": "CreditsRefilled",
        "player_id": player_id,
        "player_seq": seq,
        "request_id": request_id,
        "amount": REFILL_AMOUNT,
        "balance_before": st.credits,
        "balance_after": balance_after,
        "surge_charge_after": st.surge_charge,
    });
    let (event_id, _) = match append_event(
        &mut tx, &player_id, seq, "CreditsRefilled", state.config.version,
        &request_id, None, &payload,
    )
    .await
    {
        Ok(v) => v,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id),
    };
    let new_state = PlayerStateRow {
        credits: balance_after,
        next_seq: seq + 1,
        last_refill_at: now_unix(),
        ..st
    };
    if save_state_tx(&mut tx, &player_id, &new_state).await.is_err()
        || tx.commit().await.is_err()
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }
    Json(json!({
        "request_id": request_id,
        "event_id": event_id,
        "player_id": player_id,
        "amount": REFILL_AMOUNT,
        "balance_after": balance_after,
    }))
    .into_response()
}

async fn get_history(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let request_id = request_id_of(&headers);
    let Some(player_id) = player_for_session(&state, &headers).await else {
        return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id);
    };
    let rows = sqlx::query(
        "SELECT event_id, player_seq, event_type, request_id, payload_json, created_at
         FROM domain_events WHERE player_id = ? ORDER BY player_seq DESC LIMIT 50",
    )
    .bind(&player_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let events: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "event_id": r.get::<String, _>("event_id"),
                "player_seq": r.get::<i64, _>("player_seq"),
                "type": r.get::<String, _>("event_type"),
                "request_id": r.get::<String, _>("request_id"),
                "created_at": r.get::<i64, _>("created_at"),
                "payload": serde_json::from_str::<Value>(&r.get::<String, _>("payload_json")).unwrap_or(json!({})),
            })
        })
        .collect();
    Json(json!({ "request_id": request_id, "player_id": player_id, "events": events }))
        .into_response()
}

async fn get_replay(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(event_id): Path<String>,
) -> Response {
    let request_id = request_id_of(&headers);
    let Some(player_id) = player_for_session(&state, &headers).await else {
        return err(StatusCode::UNAUTHORIZED, "session_expired", &request_id);
    };
    let row = sqlx::query(
        "SELECT payload_json, event_hash, prev_hash FROM domain_events
         WHERE event_id = ? AND player_id = ?",
    )
    .bind(&event_id)
    .bind(&player_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    match row {
        Some(r) => Json(json!({
            "request_id": request_id,
            "event_id": event_id,
            "event_hash": r.get::<String, _>("event_hash"),
            "prev_hash": r.get::<String, _>("prev_hash"),
            "payload": serde_json::from_str::<Value>(&r.get::<String, _>("payload_json")).unwrap_or(json!({})),
        }))
        .into_response(),
        None => err(StatusCode::NOT_FOUND, "event_not_found", &request_id),
    }
}

// ---------- admin API (loopback listener only) ----------

fn admin_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    match &state.admin_token {
        None => true,
        Some(token) => headers
            .get("x-admin-token")
            .and_then(|v| v.to_str().ok())
            .map(|v| v == token)
            .unwrap_or(false),
    }
}

async fn admin_get_player(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(player_id): Path<String>,
) -> Response {
    let request_id = request_id_of(&headers);
    if !admin_authorized(&state, &headers) {
        return err(StatusCode::UNAUTHORIZED, "admin_unauthorized", &request_id);
    }
    let exists = sqlx::query("SELECT id FROM players WHERE id = ?")
        .bind(&player_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    if exists.is_none() {
        return err(StatusCode::NOT_FOUND, "player_not_found", &request_id);
    }
    let mut body = state_json(&state, &player_id).await;
    body["request_id"] = json!(request_id);
    Json(body).into_response()
}

#[derive(Deserialize)]
struct AdminCreditsRequest {
    amount: i64,
    reason: String,
    /// Optional; server auto-generates request_id when omitted (curl-friendly).
    request_id: Option<String>,
    idempotency_key: Option<String>,
}

async fn admin_post_credits(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(player_id): Path<String>,
    Json(req): Json<AdminCreditsRequest>,
) -> Response {
    let request_id = req
        .request_id
        .clone()
        .filter(|s| valid_uuid(s))
        .unwrap_or_else(|| request_id_of(&headers));
    if !admin_authorized(&state, &headers) {
        return err(StatusCode::UNAUTHORIZED, "admin_unauthorized", &request_id);
    }
    if req.amount == 0 || req.amount.abs() > ADMIN_CREDIT_CAP || req.reason.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "invalid_amount_or_reason", &request_id);
    }
    let idempotency_key = req
        .idempotency_key
        .clone()
        .filter(|s| valid_uuid(s))
        .unwrap_or_else(|| request_id.clone());

    let _guard = state.settle_lock.lock().await;
    if let Ok(Some(row)) = sqlx::query(
        "SELECT response_json FROM spin_requests WHERE player_id = ? AND idempotency_key = ?",
    )
    .bind(&player_id)
    .bind(&idempotency_key)
    .fetch_optional(&state.pool)
    .await
    {
        let stored: Value =
            serde_json::from_str(&row.get::<String, _>("response_json")).unwrap_or(json!({}));
        return Json(stored).into_response();
    }

    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id),
    };
    let st = match load_state_tx(&mut tx, &player_id, state.is_postgres).await {
        Ok(Some(st)) => st,
        _ => return err(StatusCode::NOT_FOUND, "player_not_found", &request_id),
    };
    let seq = st.next_seq;
    let balance_after = st.credits + req.amount;
    if balance_after < 0 {
        return err(StatusCode::BAD_REQUEST, "balance_would_go_negative", &request_id);
    }
    let payload = json!({
        "type": "CreditAdjustment",
        "player_id": player_id,
        "player_seq": seq,
        "request_id": request_id,
        "idempotency_key": idempotency_key,
        "actor": "admin-local",
        "amount": req.amount,
        "reason": req.reason,
        "balance_before": st.credits,
        "balance_after": balance_after,
        "surge_charge_after": st.surge_charge,
    });
    let (event_id, _) = match append_event(
        &mut tx, &player_id, seq, "CreditAdjustment", state.config.version,
        &request_id, Some(&idempotency_key), &payload,
    )
    .await
    {
        Ok(v) => v,
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id),
    };
    let new_state = PlayerStateRow {
        credits: balance_after,
        next_seq: seq + 1,
        ..st
    };
    let response = json!({
        "request_id": request_id,
        "event_id": event_id,
        "player_id": player_id,
        "amount": req.amount,
        "balance_before": payload["balance_before"],
        "balance_after": balance_after,
    });
    let stored = sqlx::query(
        "INSERT INTO spin_requests (player_id, idempotency_key, request_id, event_id, response_json)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&player_id)
    .bind(&idempotency_key)
    .bind(&request_id)
    .bind(&event_id)
    .bind(serde_json::to_string(&response).unwrap())
    .execute(&mut *tx)
    .await;
    if stored.is_err()
        || save_state_tx(&mut tx, &player_id, &new_state).await.is_err()
        || tx.commit().await.is_err()
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "internal", &request_id);
    }
    tracing::info!(%request_id, %player_id, %event_id, amount = req.amount, balance_after, "admin credit adjustment");
    Json(response).into_response()
}

/// Verify a player's hash chain and rebuild balance/surge from events,
/// comparing against the projection. Read-only.
async fn admin_verify_replay(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(player_id): Path<String>,
) -> Response {
    let request_id = request_id_of(&headers);
    if !admin_authorized(&state, &headers) {
        return err(StatusCode::UNAUTHORIZED, "admin_unauthorized", &request_id);
    }
    let rows = sqlx::query(
        "SELECT player_seq, event_type, payload_json, prev_hash, event_hash
         FROM domain_events WHERE player_id = ? ORDER BY player_seq ASC",
    )
    .bind(&player_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    if rows.is_empty() {
        return err(StatusCode::NOT_FOUND, "player_not_found", &request_id);
    }
    let mut prev_hash = "GENESIS".to_string();
    let mut chain_ok = true;
    let mut rebuilt_balance: i64 = 0;
    let mut rebuilt_surge: i64 = 0;
    let mut balance_chain_ok = true;
    for r in &rows {
        let payload_json: String = r.get("payload_json");
        let stored_prev: String = r.get("prev_hash");
        let stored_hash: String = r.get("event_hash");
        let computed = sha256_hex(format!("{stored_prev}|{payload_json}").as_bytes());
        if stored_prev != prev_hash || computed != stored_hash {
            chain_ok = false;
        }
        prev_hash = stored_hash;
        let payload: Value = serde_json::from_str(&payload_json).unwrap_or(json!({}));
        if let Some(before) = payload.get("balance_before").and_then(|v| v.as_i64()) {
            if before != rebuilt_balance {
                balance_chain_ok = false;
            }
        }
        if let Some(after) = payload.get("balance_after").and_then(|v| v.as_i64()) {
            rebuilt_balance = after;
        }
        if let Some(surge) = payload
            .pointer("/outcome/surge_charge_after")
            .and_then(|v| v.as_i64())
            .or_else(|| payload.get("surge_charge_after").and_then(|v| v.as_i64()))
        {
            rebuilt_surge = surge;
        }
    }
    let projection = state_json(&state, &player_id).await;
    Json(json!({
        "request_id": request_id,
        "player_id": player_id,
        "events": rows.len(),
        "hash_chain_ok": chain_ok,
        "balance_chain_ok": balance_chain_ok,
        "rebuilt_credits": rebuilt_balance,
        "rebuilt_surge_charge": rebuilt_surge,
        "projection_credits": projection["credits"],
        "projection_surge_charge": projection["surge_charge"],
        "projection_matches": rebuilt_balance == projection["credits"].as_i64().unwrap_or(-1)
            && rebuilt_surge == projection["surge_charge"].as_i64().unwrap_or(-1),
    }))
    .into_response()
}

/// Render a settled spin as a replay GIF (admin loopback only).
/// `event_id` may be "latest" for the player's most recent spin.
/// The recorded outcome is verified against the stored RNG seed before
/// rendering; a mismatch returns 409 instead of producing a GIF that
/// disagrees with the ledger.
async fn admin_replay_gif(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((player_id, event_id)): Path<(String, String)>,
) -> Response {
    let request_id = request_id_of(&headers);
    if !admin_authorized(&state, &headers) {
        return err(StatusCode::UNAUTHORIZED, "admin_unauthorized", &request_id);
    }
    let row = if event_id == "latest" {
        sqlx::query(
            "SELECT event_id, payload_json FROM domain_events
             WHERE player_id = ? AND event_type = 'SpinSettled'
             ORDER BY player_seq DESC LIMIT 1",
        )
        .bind(&player_id)
        .fetch_optional(&state.pool)
        .await
    } else {
        sqlx::query(
            "SELECT event_id, payload_json FROM domain_events
             WHERE player_id = ? AND event_id = ? AND event_type = 'SpinSettled'",
        )
        .bind(&player_id)
        .bind(&event_id)
        .fetch_optional(&state.pool)
        .await
    };
    let row = match row {
        Ok(Some(r)) => r,
        _ => return err(StatusCode::NOT_FOUND, "event_not_found", &request_id),
    };
    let event_id: String = row.get("event_id");
    let payload: Value =
        serde_json::from_str(&row.get::<String, _>("payload_json")).unwrap_or(json!({}));
    let outcome: SpinOutcome = match payload
        .get("outcome")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
    {
        Some(o) => o,
        None => return err(StatusCode::CONFLICT, "outcome_unreadable", &request_id),
    };
    let bet = payload.get("bet").and_then(|v| v.as_i64()).unwrap_or(0);
    let balance_before = payload
        .get("balance_before")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let balance_after = payload
        .get("balance_after")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if payload.get("config_version").and_then(|v| v.as_i64()) != Some(state.config.version) {
        return err(StatusCode::CONFLICT, "config_version_mismatch", &request_id);
    }

    // Integrity: recompute the outcome from the stored seed.
    let seed_row = sqlx::query("SELECT seed_hex FROM rng_secrets WHERE event_id = ?")
        .bind(&event_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
    let seed: [u8; 32] = match seed_row
        .and_then(|r| hex::decode(r.get::<String, _>("seed_hex")).ok())
        .and_then(|b| b.try_into().ok())
    {
        Some(seed) => seed,
        None => return err(StatusCode::CONFLICT, "seed_missing", &request_id),
    };
    let recomputed = slot_core::spin_from_seed(
        &state.config,
        bet,
        outcome.surge_charge_before,
        seed,
    );
    if serde_json::to_value(&recomputed).ok() != serde_json::to_value(&outcome).ok() {
        return err(StatusCode::CONFLICT, "outcome_mismatch", &request_id);
    }

    // Cache: events are immutable, so a cached GIF is always valid.
    // Cache failures never fail the request.
    let cache_path = state.replay_cache_dir.join(format!("{event_id}.gif"));
    let cached = tokio::fs::read(&cache_path).await.ok().filter(|b| !b.is_empty());
    let bytes = match cached {
        Some(b) => b,
        None => {
            let assets_dir = slot_render::default_assets_dir(&state.web_dir);
            let event_for_render = event_id.clone();
            let rendered = tokio::task::spawn_blocking(move || {
                slot_render::render_replay_gif(&slot_render::ReplayInput {
                    outcome: &outcome,
                    bet,
                    balance_before,
                    balance_after,
                    assets_dir: &assets_dir,
                    event_id: &event_for_render,
                })
            })
            .await;
            match rendered {
                Ok(Ok(b)) => {
                    if tokio::fs::create_dir_all(&state.replay_cache_dir).await.is_ok() {
                        let _ = tokio::fs::write(&cache_path, &b).await;
                    }
                    b
                }
                Ok(Err(e)) => {
                    tracing::error!(%request_id, error = %e, "replay gif render failed");
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "render_failed", &request_id);
                }
                Err(e) => {
                    tracing::error!(%request_id, error = %e, "replay gif task failed");
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "render_failed", &request_id);
                }
            }
        }
    };

    let mut resp = bytes.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/gif"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"replay-{event_id}.gif\""
    )) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

// ---------- main ----------

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "slot_server=info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("sim") {
        let spins: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
        let report = slot_core::simulate(&RtpConfig::v1(), 25, spins, 42);
        println!(
            "config v1 spins={} RTP={:.4} hit_rate={:.4} surge_rate={:.4}",
            report.spins, report.rtp, report.hit_rate, report.surge_rate
        );
        return;
    }

    sqlx::any::install_default_drivers();
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite://data/game.db?mode=rwc".to_string());
    let is_postgres = database_url.starts_with("postgres");
    if !is_postgres {
        if let Some(path) = database_url
            .strip_prefix("sqlite://")
            .map(|s| s.split('?').next().unwrap_or(s))
        {
            if let Some(parent) = std::path::Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).ok();
                }
            }
        }
    }
    let pool = AnyPool::connect(&database_url)
        .await
        .expect("connect database");
    let config = RtpConfig::v1();
    init_db(&pool, is_postgres, &config)
        .await
        .expect("init database schema");

    let web_dir = std::env::var("WEB_DIR").unwrap_or_else(|_| "web".to_string());
    let state = AppState {
        web_dir: std::path::PathBuf::from(&web_dir),
        replay_cache_dir: std::path::PathBuf::from(
            std::env::var("REPLAY_CACHE_DIR").unwrap_or_else(|_| "data/replays".to_string()),
        ),
        pool,
        is_postgres,
        config,
        settle_lock: Arc::new(Mutex::new(())),
        last_spin: Arc::new(Mutex::new(HashMap::new())),
        ip_hits: Arc::new(Mutex::new(HashMap::new())),
        trust_proxy: std::env::var("TRUST_PROXY").is_ok_and(|v| v == "1" || v == "true"),
        admin_token: std::env::var("ADMIN_TOKEN").ok().filter(|s| !s.is_empty()),
    };

    let public_app = Router::new()
        .route("/healthz", get(|| async { Json(json!({ "ok": true })) }))
        .route("/api/v1/session", post(post_session))
        .route("/api/v1/state", get(get_state).post(get_state))
        .route("/api/v1/spins", post(post_spin).get(get_history))
        .route("/api/v1/refill", post(post_refill))
        .route("/api/v1/spins/{event_id}/replay", get(get_replay))
        .fallback_service(ServeDir::new(&web_dir).append_index_html_on_directories(true))
        .layer(middleware::from_fn(cache_control_mw))
        .layer(middleware::from_fn(request_id_mw))
        .with_state(state.clone());

    let admin_app = Router::new()
        .route("/internal/admin/players/{player_id}", get(admin_get_player))
        .route(
            "/internal/admin/players/{player_id}/credits",
            post(admin_post_credits),
        )
        .route(
            "/internal/admin/players/{player_id}/replay-verify",
            get(admin_verify_replay),
        )
        .route(
            "/internal/admin/players/{player_id}/spins/{event_id}/replay.gif",
            get(admin_replay_gif),
        )
        .layer(middleware::from_fn(request_id_mw))
        .with_state(state);

    let bind: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".to_string())
        .parse()
        .expect("BIND must be a socket address");
    // Admin listener is loopback-only by default. In Docker, compose maps it
    // to the host loopback only (127.0.0.1:9093:9093) and sets ADMIN_BIND to
    // 0.0.0.0:9093 inside the container; never publish it on a public iface.
    let admin_bind: SocketAddr = std::env::var("ADMIN_BIND")
        .unwrap_or_else(|_| "127.0.0.1:9093".to_string())
        .parse()
        .expect("ADMIN_BIND must be a socket address");

    let public_listener = tokio::net::TcpListener::bind(bind).await.expect("bind public");
    let admin_listener = tokio::net::TcpListener::bind(admin_bind)
        .await
        .expect("bind admin");
    tracing::info!(%bind, %admin_bind, postgres = is_postgres, "cowboy777 server listening");

    tokio::select! {
        r = axum::serve(public_listener, public_app.into_make_service_with_connect_info::<SocketAddr>()) => { r.expect("public server"); }
        r = axum::serve(admin_listener, admin_app.into_make_service_with_connect_info::<SocketAddr>()) => { r.expect("admin server"); }
    }
}

// Keep Method import used by route docs/tests in some feature combos.
#[allow(dead_code)]
fn _methods() -> (Method, Method) {
    (Method::GET, Method::POST)
}
