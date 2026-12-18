use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tokio::sync::oneshot;
use tokio::net::{TcpListener, TcpStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use rusqlite::{params, Connection};

const TRANSFER_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS transfer_history (
    id          TEXT PRIMARY KEY,
    direction   TEXT NOT NULL,
    filename    TEXT NOT NULL,
    filesize    INTEGER NOT NULL,
    peer_name   TEXT NOT NULL,
    peer_ip     TEXT NOT NULL,
    status      TEXT NOT NULL,
    timestamp   INTEGER NOT NULL,
    save_path   TEXT
);
CREATE INDEX IF NOT EXISTS idx_transfer_history_timestamp ON transfer_history(timestamp DESC);
CREATE TABLE IF NOT EXISTS transfer_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

static TRANSFER_DB_READY: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub id: String,
    pub direction: String,
    pub filename: String,
    pub filesize: u64,
    pub peer_name: String,
    pub peer_ip: String,
    pub status: String,
    pub timestamp: u64,
    pub save_path: Option<String>,
}

/// 获取局域网传输独立数据库路径（mtool_transfer.db）
pub fn get_transfer_db_path() -> PathBuf {
    crate::file_search::get_app_data_dir().join("mtool_transfer.db")
}

/// 打开并确保传输历史数据库结构就绪
fn open_transfer_db_at(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create transfer db dir: {}", e))?;
    }
    let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
    conn.busy_timeout(Duration::from_secs(10))
        .map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;",
    )
    .map_err(|e| e.to_string())?;
    conn.execute_batch(TRANSFER_SCHEMA_SQL)
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// 将旧版存放在 mtool_index.db 中的传输历史一次性无损迁移到 mtool_transfer.db
fn migrate_legacy_history_between(
    transfer_db_path: &Path,
    legacy_db_path: &Path,
) -> Result<usize, String> {
    let mut target = open_transfer_db_at(transfer_db_path)?;

    // 已迁移过则直接返回，避免清空历史后旧数据复活
    let already_migrated = target
        .query_row(
            "SELECT value FROM transfer_meta WHERE key = 'migrated_from_index_db'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map(|v| v == "1")
        .unwrap_or(false);
    if already_migrated {
        return Ok(0);
    }

    if !legacy_db_path.exists() {
        target
            .execute(
                "INSERT OR REPLACE INTO transfer_meta (key, value) VALUES ('migrated_from_index_db', '1')",
                [],
            )
            .map_err(|e| e.to_string())?;
        return Ok(0);
    }

    let legacy = Connection::open(legacy_db_path)
        .map_err(|e| format!("Failed to open legacy index db: {}", e))?;
    let _ = legacy.busy_timeout(Duration::from_secs(3));

    let has_table = legacy
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'transfer_history'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    let mut legacy_records = Vec::new();
    if has_table {
        let mut stmt = legacy
            .prepare(
                "SELECT id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path
                 FROM transfer_history",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(HistoryRecord {
                    id: row.get(0)?,
                    direction: row.get(1)?,
                    filename: row.get(2)?,
                    filesize: row.get(3)?,
                    peer_name: row.get(4)?,
                    peer_ip: row.get(5)?,
                    status: row.get(6)?,
                    timestamp: row.get(7)?,
                    save_path: row.get(8)?,
                })
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            if let Ok(record) = r {
                legacy_records.push(record);
            }
        }
    }

    let tx = target.transaction().map_err(|e| e.to_string())?;
    let mut migrated_count = 0usize;
    for record in &legacy_records {
        let affected = tx
            .execute(
                "INSERT OR IGNORE INTO transfer_history
                 (id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    record.id,
                    record.direction,
                    record.filename,
                    record.filesize,
                    record.peer_name,
                    record.peer_ip,
                    record.status,
                    record.timestamp,
                    record.save_path,
                ],
            )
            .map_err(|e| e.to_string())?;
        migrated_count += affected;
    }
    tx.execute(
        "INSERT OR REPLACE INTO transfer_meta (key, value) VALUES ('migrated_from_index_db', '1')",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;

    Ok(migrated_count)
}

/// 初始化传输历史独立数据库并按需迁移旧历史记录
pub fn init_transfer_db() -> Result<usize, String> {
    let transfer_db_path = get_transfer_db_path();
    let legacy_db_path = PathBuf::from(crate::file_search::get_db_path());
    let migrated = migrate_legacy_history_between(&transfer_db_path, &legacy_db_path)?;
    TRANSFER_DB_READY.store(true, Ordering::Release);
    Ok(migrated)
}

/// 确保传输历史数据库已完成初始化与一次性迁移
fn ensure_transfer_db_ready() {
    if !TRANSFER_DB_READY.load(Ordering::Acquire) {
        if let Err(e) = init_transfer_db() {
            eprintln!("[mtool transfer] init/migrate transfer db failed: {}", e);
        }
    }
}

/// 向指定数据库写入一条传输历史记录（带退避重试）
fn insert_history_record_at(
    db_path: &Path,
    id: &str,
    direction: &str,
    filename: &str,
    filesize: u64,
    peer_name: &str,
    peer_ip: &str,
    status: &str,
    save_path: Option<&str>,
) -> Result<(), String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let retry_delays_ms = [100u64, 200, 400];
    let mut last_err = String::new();
    for attempt in 0..=retry_delays_ms.len() {
        let write_res = open_transfer_db_at(db_path).and_then(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO transfer_history (id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        });
        match write_res {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e;
                if let Some(&delay_ms) = retry_delays_ms.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
            }
        }
    }
    Err(last_err)
}

/// 从指定数据库读取全部传输历史记录（按时间倒序）
fn query_history_records_at(db_path: &Path) -> Result<Vec<HistoryRecord>, String> {
    let conn = open_transfer_db_at(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path
             FROM transfer_history
             ORDER BY timestamp DESC",
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([], |row| {
            Ok(HistoryRecord {
                id: row.get(0)?,
                direction: row.get(1)?,
                filename: row.get(2)?,
                filesize: row.get(3)?,
                peer_name: row.get(4)?,
                peer_ip: row.get(5)?,
                status: row.get(6)?,
                timestamp: row.get(7)?,
                save_path: row.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut records = Vec::new();
    for r in rows {
        if let Ok(record) = r {
            records.push(record);
        }
    }
    Ok(records)
}

pub fn insert_history_record(
    id: &str,
    direction: &str,
    filename: &str,
    filesize: u64,
    peer_name: &str,
    peer_ip: &str,
    status: &str,
    save_path: Option<&str>,
) -> Result<(), String> {
    ensure_transfer_db_ready();
    let db_path = get_transfer_db_path();
    insert_history_record_at(
        &db_path,
        id,
        direction,
        filename,
        filesize,
        peer_name,
        peer_ip,
        status,
        save_path,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub ip: String,
    pub port: u16,
    pub hostname: String,
    pub alias: String,
    pub added_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConfigData {
    pub save_dir: Option<String>,
    pub trusted_peers: Vec<PeerInfo>,
}

#[derive(Debug, Serialize)]
pub struct LocalTransferInfo {
    pub ips: Vec<String>,
    pub port: u16,
    pub hostname: String,
}

#[derive(Debug, Serialize)]
pub struct SelectedFileInfo {
    pub path: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone)]
pub struct TransferState {
    pub config: Arc<RwLock<ConfigData>>,
    pub config_path: std::path::PathBuf,
    pub pending_friends: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    pub active_transfers: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    pub local_port: Arc<Mutex<u16>>,
}

impl TransferState {
    pub fn new() -> Self {
        let config_path = get_config_path();
        let config = match std::fs::read_to_string(&config_path) {
            Ok(content) => serde_json::from_str::<ConfigData>(&content).unwrap_or_default(),
            Err(_) => ConfigData::default(),
        };

        Self {
            config: Arc::new(RwLock::new(config)),
            config_path,
            pending_friends: Arc::new(Mutex::new(HashMap::new())),
            active_transfers: Arc::new(Mutex::new(HashMap::new())),
            local_port: Arc::new(Mutex::new(0)),
        }
    }

    pub fn save_config(&self, data: &ConfigData) -> Result<(), String> {
        let content = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
        std::fs::write(&self.config_path, content).map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn get_config_path() -> std::path::PathBuf {
    let data_dir = dirs::data_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    let app_dir = data_dir.join("mtool");
    std::fs::create_dir_all(&app_dir).ok();
    app_dir.join("mtool_transfer_config.json")
}

pub fn get_local_ips() -> Vec<String> {
    let mut ips = Vec::new();
    if let Ok(interfaces) = get_if_addrs::get_if_addrs() {
        for interface in interfaces {
            if !interface.is_loopback() {
                if let std::net::IpAddr::V4(ipv4) = interface.ip() {
                    ips.push(ipv4.to_string());
                }
            }
        }
    }
    if ips.is_empty() {
        ips.push("127.0.0.1".to_string());
    }
    ips
}

pub fn get_system_hostname() -> String {
    #[cfg(target_os = "windows")]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows Device".to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Try getting hostname via libc::gethostname first
        let mut buf = vec![0u8; 256];
        let res = unsafe {
            libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len())
        };
        if res == 0 {
            if let Some(pos) = buf.iter().position(|&b| b == 0) {
                if let Ok(s) = String::from_utf8(buf[..pos].to_vec()) {
                    let s_trimmed = s.trim().to_string();
                    if !s_trimmed.is_empty() {
                        return s_trimmed;
                    }
                }
            }
        }

        // Fallback to env var or file
        std::env::var("HOSTNAME")
            .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
            .unwrap_or_else(|_| "macOS/Linux Device".to_string())
    }
}

pub fn is_lan_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ipv4) => {
            ipv4.is_private() || ipv4.is_loopback() || ipv4.is_link_local()
        }
        std::net::IpAddr::V6(ipv6) => {
            ipv6.is_loopback() ||
            (ipv6.segments()[0] & 0xfe00 == 0xfc00) || // ULA
            (ipv6.segments()[0] & 0xffc0 == 0xfe80)    // Link-local
        }
    }
}

async fn read_frame(stream: &mut TcpStream) -> Result<String, String> {
    let mut len_bytes = [0u8; 4];
    stream.read_exact(&mut len_bytes).await.map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > 10 * 1024 * 1024 {
        return Err("Frame too large (>10MB)".to_string());
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
    String::from_utf8(buf).map_err(|e| e.to_string())
}

async fn write_frame(stream: &mut TcpStream, msg: &str) -> Result<(), String> {
    let bytes = msg.as_bytes();
    let len = bytes.len() as u32;
    stream.write_all(&len.to_be_bytes()).await.map_err(|e| e.to_string())?;
    stream.write_all(bytes).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn start_file_transfer_server(app: AppHandle, state: TransferState) {
    let mut port = 52026;
    let listener = loop {
        match TcpListener::bind(format!("0.0.0.0:{}", port)).await {
            Ok(l) => break l,
            Err(e) => {
                port += 1;
                if port > 52035 {
                    eprintln!("[mtool server] Failed to bind to any port: {}", e);
                    return;
                }
            }
        }
    };

    {
        let mut p = state.local_port.lock().await;
        *p = port;
    }

    println!("[mtool server] listening on port {}", port);

    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                if !is_lan_ip(addr.ip()) {
                    println!("[mtool server] Rejecting non-LAN IP: {}", addr.ip());
                    continue;
                }

                let app_clone = app.clone();
                let state_clone = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_incoming_connection(app_clone, state_clone, stream, addr.ip().to_string()).await {
                        eprintln!("[mtool server] handle connection err from {}: {}", addr.ip(), e);
                    }
                });
            }
            Err(e) => {
                eprintln!("[mtool server] accept error: {}", e);
            }
        }
    }
}

async fn handle_incoming_connection(
    app: AppHandle,
    state: TransferState,
    mut stream: TcpStream,
    peer_ip: String,
) -> Result<(), String> {
    let frame = read_frame(&mut stream).await?;
    let req: serde_json::Value = serde_json::from_str(&frame).map_err(|e| e.to_string())?;
    let req_type = req["type"].as_str().ok_or("Missing request type")?;

    match req_type {
        "FriendRequest" => {
            let sender_name = req["sender_name"].as_str().unwrap_or("Unknown Device").to_string();
            let sender_port = req["sender_port"].as_u64().unwrap_or(52026) as u16;
            let request_id = format!("req-{}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
            let (tx, rx) = oneshot::channel();
            
            {
                let mut pending = state.pending_friends.lock().await;
                pending.insert(request_id.clone(), tx);
            }

            app.emit("friend-request", serde_json::json!({
                "request_id": request_id,
                "sender_ip": peer_ip,
                "sender_name": sender_name,
                "sender_port": sender_port,
            })).ok();

            let accepted = match tokio::time::timeout(std::time::Duration::from_secs(60), rx).await {
                Ok(Ok(ans)) => ans,
                _ => {
                    let mut pending = state.pending_friends.lock().await;
                    pending.remove(&request_id);
                    false
                }
            };

            let my_hostname = get_system_hostname();
            let my_local_port = {
                let p = state.local_port.lock().await;
                *p
            };
            let resp = serde_json::json!({
                "type": "FriendResponse",
                "accepted": accepted,
                "sender_name": my_hostname,
                "sender_port": my_local_port,
            });

            write_frame(&mut stream, &resp.to_string()).await?;

            if accepted {
                let mut conf = state.config.write().await;
                conf.trusted_peers.retain(|p| !(p.ip == peer_ip && p.port == sender_port));
                conf.trusted_peers.push(PeerInfo {
                    ip: peer_ip.clone(),
                    port: sender_port,
                    hostname: sender_name,
                    alias: String::new(),
                    added_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
                });
                state.save_config(&conf)?;
                app.emit("trusted-peers-updated", ()).ok();
            }
        }
        "TransferRequest" => {
            let sender_port = req["sender_port"].as_u64().unwrap_or(0) as u16;
            let sender_name = req["sender_name"].as_str().unwrap_or("Unknown Device").to_string();
            let transfer_id = req["transfer_id"].as_str().ok_or("Missing transfer_id")?.to_string();
            let filename = req["filename"].as_str().ok_or("Missing filename")?.to_string();
            let filesize = req["filesize"].as_u64().ok_or("Missing filesize")?;

            // Limit check: max 10GB (10 * 1024 * 1024 * 1024)
            if filesize > 10 * 1024 * 1024 * 1024 {
                let resp = serde_json::json!({
                    "type": "TransferResponse",
                    "accepted": false,
                    "reason": "File size exceeds 10GB limit",
                });
                write_frame(&mut stream, &resp.to_string()).await?;
                return Err("File size exceeds 10GB limit".to_string());
            }

            let is_trusted = {
                let conf = state.config.read().await;
                conf.trusted_peers.iter().any(|p| {
                    if sender_port > 0 {
                        p.ip == peer_ip && p.port == sender_port && p.hostname == sender_name
                    } else {
                        p.ip == peer_ip
                    }
                })
            };

            if !is_trusted {
                let resp = serde_json::json!({
                    "type": "TransferResponse",
                    "accepted": false,
                    "reason": "Not in trusted devices list",
                });
                write_frame(&mut stream, &resp.to_string()).await?;
                return Err("Untrusted peer attempted file transfer".to_string());
            }

            let resp = serde_json::json!({
                "type": "TransferResponse",
                "accepted": true,
            });
            write_frame(&mut stream, &resp.to_string()).await?;

            let app_clone = app.clone();
            let state_clone = state.clone();
            let transfer_id_clone = transfer_id.clone();
            let peer_ip_clone = peer_ip.clone();
            
            let handle = tokio::spawn(async move {
                let transfer_id_err = transfer_id_clone.clone();
                let app_err = app_clone.clone();
                let state_err = state_clone.clone();
                if let Err(e) = recv_file_task(app_clone, state_clone, transfer_id_clone, stream, filename, filesize, sender_name, peer_ip_clone).await {
                    eprintln!("[mtool server] receive file err: {}", e);
                    app_err.emit("recv-error", serde_json::json!({
                        "transfer_id": transfer_id_err,
                        "error_message": e,
                    })).ok();
                    let mut active = state_err.active_transfers.lock().await;
                    active.remove(&transfer_id_err);
                }
            });

            {
                let mut active = state.active_transfers.lock().await;
                active.insert(transfer_id, handle);
            }
        }
        _ => return Err(format!("Unknown request type: {}", req_type)),
    }
    Ok(())
}

struct FileCleanupGuard {
    path: std::path::PathBuf,
    active: bool,
}

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            let path_clone = self.path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                std::fs::remove_file(&path_clone).ok();
            });
        }
    }
}

async fn recv_file_task_inner(
    app: AppHandle,
    state: TransferState,
    transfer_id: String,
    mut stream: TcpStream,
    filename: String,
    filesize: u64,
    sender_name: String,
    sender_ip: String,
) -> Result<String, String> {
    let save_dir = {
        let conf = state.config.read().await;
        conf.save_dir.clone()
    };
    
    let save_dir_path = match save_dir {
        Some(path) => std::path::PathBuf::from(path),
        None => dirs::download_dir().ok_or_else(|| "Could not locate Downloads directory".to_string())?,
    };

    std::fs::create_dir_all(&save_dir_path).map_err(|e| format!("Failed to create save directory: {}", e))?;

    let safe_filename = std::path::Path::new(&filename)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());

    let mut target_path = save_dir_path.join(&safe_filename);
    let mut file_idx = 1;
    let path_clone = target_path.clone();
    let stem = path_clone.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let extension = path_clone.extension().unwrap_or_default().to_string_lossy().to_string();
    while target_path.exists() {
        let new_name = if extension.is_empty() {
            format!("{} ({})", stem, file_idx)
        } else {
            format!("{} ({}).{}", stem, file_idx, extension)
        };
        target_path = save_dir_path.join(new_name);
        file_idx += 1;
    }

    let mut file = tokio::fs::File::create(&target_path).await.map_err(|e| format!("Failed to create destination file: {}", e))?;
    let mut cleanup_guard = FileCleanupGuard { path: target_path.clone(), active: true };

    app.emit("recv-started", serde_json::json!({
        "transfer_id": transfer_id,
        "filename": target_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| safe_filename.clone()),
        "filesize": filesize,
        "sender_name": sender_name,
        "sender_ip": sender_ip,
        "save_path": target_path.to_string_lossy().to_string(),
    })).ok();

    let mut buf = vec![0u8; 64 * 1024];
    let mut bytes_received = 0u64;
    let start_time = std::time::Instant::now();
    let mut last_emit = std::time::Instant::now();

    loop {
        let n = stream.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).await.map_err(|e| format!("File write error: {}", e))?;
        bytes_received += n as u64;

        let now = std::time::Instant::now();
        if now.duration_since(last_emit) >= std::time::Duration::from_millis(200) || bytes_received == filesize {
            last_emit = now;
            let elapsed = start_time.elapsed().as_secs_f64();
            let speed = if elapsed > 0.0 { bytes_received as f64 / elapsed } else { 0.0 };
            app.emit("recv-progress", serde_json::json!({
                "transfer_id": transfer_id,
                "bytes_received": bytes_received,
                "total_bytes": filesize,
                "speed": speed,
            })).ok();
        }

        if bytes_received >= filesize {
            break;
        }
    }

    file.flush().await.ok();
    
    if bytes_received < filesize {
        return Err(format!("Transfer interrupted: received {} of {} bytes", bytes_received, filesize));
    }

    cleanup_guard.active = false;

    Ok(target_path.to_string_lossy().to_string())
}

pub async fn recv_file_task(
    app: AppHandle,
    state: TransferState,
    transfer_id: String,
    stream: TcpStream,
    filename: String,
    filesize: u64,
    sender_name: String,
    sender_ip: String,
) -> Result<(), String> {
    let res = recv_file_task_inner(
        app.clone(),
        state.clone(),
        transfer_id.clone(),
        stream,
        filename.clone(),
        filesize,
        sender_name.clone(),
        sender_ip.clone(),
    ).await;

    {
        let mut active = state.active_transfers.lock().await;
        active.remove(&transfer_id);
    }

    // 先将传输历史可靠落库，再向前端派发完成与刷新事件，避免事件到达早于落库
    match &res {
        Ok(save_path) => {
            let resolved_filename = Path::new(save_path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(filename);
            let record_id = transfer_id.clone();
            let record_peer_name = sender_name.clone();
            let record_peer_ip = sender_ip.clone();
            let record_save_path = save_path.clone();
            let write_res = tauri::async_runtime::spawn_blocking(move || {
                insert_history_record(
                    &record_id,
                    "recv",
                    &resolved_filename,
                    filesize,
                    &record_peer_name,
                    &record_peer_ip,
                    "success",
                    Some(&record_save_path),
                )
            })
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    eprintln!("[mtool transfer] failed to save recv success history ({}): {}", transfer_id, err);
                }
                Err(err) => {
                    eprintln!("[mtool transfer] recv success history task join error ({}): {}", transfer_id, err);
                }
            }
            app.emit("recv-success", serde_json::json!({
                "transfer_id": transfer_id,
                "save_path": save_path,
            })).ok();
            app.emit("history-updated", ()).ok();
        }
        Err(_) => {
            let record_id = transfer_id.clone();
            let record_filename = filename.clone();
            let record_peer_name = sender_name.clone();
            let record_peer_ip = sender_ip.clone();
            let write_res = tauri::async_runtime::spawn_blocking(move || {
                insert_history_record(
                    &record_id,
                    "recv",
                    &record_filename,
                    filesize,
                    &record_peer_name,
                    &record_peer_ip,
                    "failed",
                    None,
                )
            })
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    eprintln!("[mtool transfer] failed to save recv failed history ({}): {}", transfer_id, err);
                }
                Err(err) => {
                    eprintln!("[mtool transfer] recv failed history task join error ({}): {}", transfer_id, err);
                }
            }
            app.emit("history-updated", ()).ok();
        }
    }

    res.map(|_| ())
}

async fn send_file_task_inner(
    app: AppHandle,
    state: TransferState,
    transfer_id: String,
    receiver_addr: String,
    file_path: String,
    filename: String,
    filesize: u64,
) -> Result<(), String> {
    let mut stream = TcpStream::connect(&receiver_addr).await.map_err(|e| format!("Failed to connect to {}: {}", receiver_addr, e))?;

    let my_local_port = {
        let p = state.local_port.lock().await;
        *p
    };
    let my_hostname = get_system_hostname();
    let req = serde_json::json!({
        "type": "TransferRequest",
        "transfer_id": transfer_id,
        "sender_name": my_hostname,
        "sender_port": my_local_port,
        "filename": filename,
        "filesize": filesize,
    });
    write_frame(&mut stream, &req.to_string()).await?;

    let frame = read_frame(&mut stream).await?;
    let resp: serde_json::Value = serde_json::from_str(&frame).map_err(|e| e.to_string())?;
    let accepted = resp["accepted"].as_bool().unwrap_or(false);

    if !accepted {
        let reason = resp["reason"].as_str().unwrap_or("Rejected by receiver").to_string();
        return Err(format!("Rejected: {}", reason));
    }

    app.emit("send-started", serde_json::json!({
        "transfer_id": transfer_id,
        "filename": filename,
        "filesize": filesize,
    })).ok();

    let mut file = tokio::fs::File::open(&file_path).await.map_err(|e| format!("Failed to open file: {}", e))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut bytes_sent = 0u64;
    let start_time = std::time::Instant::now();
    let mut last_emit = std::time::Instant::now();

    loop {
        let n = file.read(&mut buf).await.map_err(|e| format!("File read error: {}", e))?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n]).await.map_err(|e| format!("Network write error: {}", e))?;
        bytes_sent += n as u64;

        let now = std::time::Instant::now();
        if now.duration_since(last_emit) >= std::time::Duration::from_millis(200) || bytes_sent == filesize {
            last_emit = now;
            let elapsed = start_time.elapsed().as_secs_f64();
            let speed = if elapsed > 0.0 { bytes_sent as f64 / elapsed } else { 0.0 };
            app.emit("send-progress", serde_json::json!({
                "transfer_id": transfer_id,
                "bytes_sent": bytes_sent,
                "total_bytes": filesize,
                "speed": speed,
            })).ok();
        }
    }

    if bytes_sent < filesize {
        return Err(format!("File read completed prematurely: sent {} of {} bytes", bytes_sent, filesize));
    }

    stream.flush().await.ok();

    Ok(())
}

pub async fn send_file_task(
    app: AppHandle,
    state: TransferState,
    transfer_id: String,
    receiver_addr: String,
    file_path: String,
    filename: String,
    filesize: u64,
) -> Result<(), String> {
    let receiver_ip = receiver_addr.split(':').next().unwrap_or(&receiver_addr).to_string();

    let res = send_file_task_inner(
        app.clone(),
        state.clone(),
        transfer_id.clone(),
        receiver_addr,
        file_path,
        filename.clone(),
        filesize,
    ).await;

    {
        let mut active = state.active_transfers.lock().await;
        active.remove(&transfer_id);
    }

    let peer_name = {
        let conf = state.config.read().await;
        conf.trusted_peers.iter()
            .find(|p| p.ip == receiver_ip)
            .map(|p| if p.alias.is_empty() { p.hostname.clone() } else { p.alias.clone() })
            .unwrap_or_else(|| receiver_ip.clone())
    };

    // 先落库再发事件，确保前端刷新能立即读到记录
    match &res {
        Ok(_) => {
            let record_id = transfer_id.clone();
            let record_filename = filename.clone();
            let record_peer_name = peer_name.clone();
            let record_peer_ip = receiver_ip.clone();
            let write_res = tauri::async_runtime::spawn_blocking(move || {
                insert_history_record(
                    &record_id,
                    "send",
                    &record_filename,
                    filesize,
                    &record_peer_name,
                    &record_peer_ip,
                    "success",
                    None,
                )
            })
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    eprintln!("[mtool transfer] failed to save send success history ({}): {}", transfer_id, err);
                }
                Err(err) => {
                    eprintln!("[mtool transfer] send success history task join error ({}): {}", transfer_id, err);
                }
            }
            app.emit("send-success", serde_json::json!({
                "transfer_id": transfer_id,
            })).ok();
            app.emit("history-updated", ()).ok();
        }
        Err(e) => {
            let rejected_reason = e.strip_prefix("Rejected:").map(|s| s.trim().to_string());
            let status = if rejected_reason.is_some() {
                "rejected"
            } else {
                "failed"
            };
            let record_id = transfer_id.clone();
            let record_filename = filename.clone();
            let record_peer_name = peer_name.clone();
            let record_peer_ip = receiver_ip.clone();
            let status_owned = status.to_string();
            let write_res = tauri::async_runtime::spawn_blocking(move || {
                insert_history_record(
                    &record_id,
                    "send",
                    &record_filename,
                    filesize,
                    &record_peer_name,
                    &record_peer_ip,
                    &status_owned,
                    None,
                )
            })
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    eprintln!("[mtool transfer] failed to save send {} history ({}): {}", status, transfer_id, err);
                }
                Err(err) => {
                    eprintln!("[mtool transfer] send {} history task join error ({}): {}", status, transfer_id, err);
                }
            }
            if let Some(reason) = rejected_reason {
                app.emit("send-rejected", serde_json::json!({
                    "transfer_id": transfer_id,
                    "reason": reason,
                })).ok();
            }
            app.emit("history-updated", ()).ok();
        }
    }

    res
}


// ── Tauri Commands ────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_local_transfer_info(
    state: tauri::State<'_, TransferState>,
) -> Result<LocalTransferInfo, String> {
    let ips = get_local_ips();
    let port = *state.local_port.lock().await;
    let hostname = get_system_hostname();
    Ok(LocalTransferInfo { ips, port, hostname })
}

#[tauri::command]
pub async fn get_transfer_config(
    state: tauri::State<'_, TransferState>,
) -> Result<ConfigData, String> {
    let conf = state.config.read().await;
    Ok(conf.clone())
}

#[tauri::command]
pub async fn update_save_dir(
    state: tauri::State<'_, TransferState>,
    save_dir: Option<String>,
) -> Result<(), String> {
    let mut conf = state.config.write().await;
    conf.save_dir = save_dir;
    state.save_config(&conf)?;
    Ok(())
}

#[tauri::command]
pub async fn select_save_dir(
    state: tauri::State<'_, TransferState>,
) -> Result<Option<String>, String> {
    let save_path = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new().pick_folder()
    }).await.map_err(|e| e.to_string())?;

    if let Some(path) = save_path {
        let path_str = path.to_string_lossy().to_string();
        let mut conf = state.config.write().await;
        conf.save_dir = Some(path_str.clone());
        state.save_config(&conf)?;
        Ok(Some(path_str))
    } else {
        Ok(None)
    }
}

#[tauri::command]
pub async fn remove_trusted_peer(
    app: tauri::AppHandle,
    state: tauri::State<'_, TransferState>,
    ip: String,
    port: u16,
) -> Result<(), String> {
    let mut conf = state.config.write().await;
    conf.trusted_peers.retain(|p| !(p.ip == ip && p.port == port));
    state.save_config(&conf)?;
    app.emit("trusted-peers-updated", ()).ok();
    Ok(())
}

#[tauri::command]
pub async fn update_peer_alias(
    app: tauri::AppHandle,
    state: tauri::State<'_, TransferState>,
    ip: String,
    port: u16,
    alias: String,
) -> Result<(), String> {
    let mut conf = state.config.write().await;
    if let Some(peer) = conf.trusted_peers.iter_mut().find(|p| p.ip == ip && p.port == port) {
        peer.alias = alias;
        state.save_config(&conf)?;
        app.emit("trusted-peers-updated", ()).ok();
        Ok(())
    } else {
        Err("Peer not found".to_string())
    }
}

#[tauri::command]
pub async fn send_friend_request(
    app: tauri::AppHandle,
    state: tauri::State<'_, TransferState>,
    ip: String,
    port: u16,
) -> Result<String, String> {
    let my_hostname = get_system_hostname();
    let my_local_port = {
        let p = state.local_port.lock().await;
        *p
    };
    let req = serde_json::json!({
        "type": "FriendRequest",
        "sender_name": my_hostname,
        "sender_port": my_local_port,
    });

    let addr = format!("{}:{}", ip, port);
    let mut stream = TcpStream::connect(&addr).await.map_err(|e| format!("Failed to connect to {}: {}", addr, e))?;

    write_frame(&mut stream, &req.to_string()).await?;

    let frame = read_frame(&mut stream).await?;
    let resp: serde_json::Value = serde_json::from_str(&frame).map_err(|e| e.to_string())?;
    let accepted = resp["accepted"].as_bool().unwrap_or(false);
    let peer_hostname = resp["sender_name"].as_str().unwrap_or("Unknown Device").to_string();
    let peer_port = resp["sender_port"].as_u64().unwrap_or(port as u64) as u16;

    if accepted {
        let mut conf = state.config.write().await;
        conf.trusted_peers.retain(|p| !(p.ip == ip && p.port == peer_port));
        conf.trusted_peers.push(PeerInfo {
            ip: ip.clone(),
            port: peer_port,
            hostname: peer_hostname.clone(),
            alias: String::new(),
            added_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        });
        state.save_config(&conf)?;
        app.emit("trusted-peers-updated", ()).ok();
        Ok(peer_hostname)
    } else {
        Err("Friend request rejected".to_string())
    }
}

#[tauri::command]
pub async fn respond_friend_request(
    state: tauri::State<'_, TransferState>,
    request_id: String,
    accept: bool,
) -> Result<(), String> {
    let mut pending = state.pending_friends.lock().await;
    if let Some(tx) = pending.remove(&request_id) {
        let _ = tx.send(accept);
        Ok(())
    } else {
        Err("Request not found or expired".to_string())
    }
}

#[tauri::command]
pub async fn send_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, TransferState>,
    receiver_ip: String,
    receiver_port: u16,
    file_path: String,
) -> Result<String, String> {
    let path = std::path::Path::new(&file_path);
    if !path.is_file() {
        return Err("File not found".to_string());
    }
    let filename = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".to_string());
    let filesize = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let transfer_id = format!("send-{}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
    let transfer_id_task = transfer_id.clone();

    let state_clone = state.inner().clone();
    let app_clone = app.clone();
    let file_path_clone = file_path.clone();
    let receiver_addr = format!("{}:{}", receiver_ip, receiver_port);

    let handle = tokio::spawn(async move {
        if let Err(e) = send_file_task(app_clone.clone(), state_clone, transfer_id_task.clone(), receiver_addr, file_path_clone, filename, filesize).await {
            if !e.starts_with("Rejected:") {
                app_clone.emit("send-error", serde_json::json!({
                    "transfer_id": transfer_id_task,
                    "error_message": e,
                })).ok();
            }
        }
    });

    {
        let mut active = state.active_transfers.lock().await;
        active.insert(transfer_id.clone(), handle);
    }

    Ok(transfer_id)
}

#[tauri::command]
pub async fn select_file_to_send() -> Result<Option<SelectedFileInfo>, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new().pick_file()
    }).await.map_err(|e| e.to_string())?;

    if let Some(path) = picked {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Ok(Some(SelectedFileInfo {
            path: path.to_string_lossy().to_string(),
            name,
            size,
        }))
    } else {
        Ok(None)
    }
}

#[tauri::command]
pub fn get_file_info(path: String) -> Result<SelectedFileInfo, String> {
    let p = std::path::Path::new(&path);
    if !p.is_file() {
        return Err("Not a file".to_string());
    }
    let name = p
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    Ok(SelectedFileInfo {
        path,
        name,
        size,
    })
}

#[tauri::command]
pub async fn cancel_transfer(
    state: tauri::State<'_, TransferState>,
    transfer_id: String,
) -> Result<(), String> {
    let mut active = state.active_transfers.lock().await;
    if let Some(handle) = active.remove(&transfer_id) {
        handle.abort();
        Ok(())
    } else {
        Err("Transfer task not found".to_string())
    }
}

#[tauri::command]
pub async fn delete_local_file(
    state: tauri::State<'_, TransferState>,
    path: String,
) -> Result<(), String> {
    let save_dir = {
        let conf = state.config.read().await;
        conf.save_dir.clone()
    };
    
    let save_dir_path = match save_dir {
        Some(p) => std::path::PathBuf::from(p),
        None => dirs::download_dir().ok_or_else(|| "Could not locate Downloads directory".to_string())?,
    };

    let target_path = std::path::Path::new(&path);
    if !target_path.exists() {
        return Err("File does not exist".to_string());
    }

    let canonical_target = target_path.canonicalize().map_err(|e| format!("Invalid target path: {}", e))?;
    
    if !save_dir_path.exists() {
        std::fs::create_dir_all(&save_dir_path).map_err(|e| format!("Failed to create save directory: {}", e))?;
    }
    let canonical_save_dir = save_dir_path.canonicalize().map_err(|e| format!("Invalid save directory: {}", e))?;

    if !canonical_target.starts_with(&canonical_save_dir) {
        return Err("Access denied: path is outside the save directory".to_string());
    }

    std::fs::remove_file(canonical_target).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_history_records() -> Result<Vec<HistoryRecord>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        ensure_transfer_db_ready();
        let db_path = get_transfer_db_path();
        query_history_records_at(&db_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_history_record(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        ensure_transfer_db_ready();
        let db_path = get_transfer_db_path();
        let conn = open_transfer_db_at(&db_path)?;
        conn.execute("DELETE FROM transfer_history WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn clear_history_records() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        ensure_transfer_db_ready();
        let db_path = get_transfer_db_path();
        let conn = open_transfer_db_at(&db_path)?;
        conn.execute("DELETE FROM transfer_history", [])
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(tag: &str) -> TempDirGuard {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mtool-transfer-test-{tag}-{nanos}-{seq}"));
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[test]
    fn insert_and_query_transfer_history_in_isolated_db() {
        let dir = make_temp_dir("crud");
        let db_path = dir.0.join("mtool_transfer.db");

        insert_history_record_at(
            &db_path,
            "recv-1",
            "recv",
            "rtpay-ums.jar",
            70_000_000,
            "老马",
            "172.17.236.59",
            "success",
            Some("/tmp/rtpay-ums.jar"),
        )
        .unwrap();

        let records = query_history_records_at(&db_path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "recv-1");
        assert_eq!(records[0].direction, "recv");
        assert_eq!(records[0].filename, "rtpay-ums.jar");
        assert_eq!(records[0].filesize, 70_000_000);
        assert_eq!(records[0].save_path.as_deref(), Some("/tmp/rtpay-ums.jar"));
    }

    #[test]
    fn migrate_legacy_history_once_and_do_not_resurrect_after_clear() {
        let dir = make_temp_dir("migrate");
        let legacy_path = dir.0.join("mtool_index.db");
        let transfer_path = dir.0.join("mtool_transfer.db");

        // 构造包含旧版传输记录的 mtool_index.db
        crate::file_search::init_db(legacy_path.to_str().unwrap()).unwrap();
        let legacy_conn = Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute(
                "INSERT INTO transfer_history (id, direction, filename, filesize, peer_name, peer_ip, status, timestamp, save_path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    "legacy-1",
                    "recv",
                    "rtpay-ums-20261209.jar",
                    69_400_000u64,
                    "老马",
                    "172.17.236.59",
                    "success",
                    1765241726000u64,
                    "D:\\Desktop\\rongtong\\mtool\\rtpay-ums-20261209.jar",
                ],
            )
            .unwrap();
        drop(legacy_conn);

        // 首次迁移应搬运 1 条记录
        let migrated = migrate_legacy_history_between(&transfer_path, &legacy_path).unwrap();
        assert_eq!(migrated, 1);

        let records = query_history_records_at(&transfer_path).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, "legacy-1");
        assert_eq!(records[0].filename, "rtpay-ums-20261209.jar");

        // 模拟用户清空历史后再次启动触发迁移，旧记录不应复活
        let conn = open_transfer_db_at(&transfer_path).unwrap();
        conn.execute("DELETE FROM transfer_history", []).unwrap();
        drop(conn);

        let migrated_again = migrate_legacy_history_between(&transfer_path, &legacy_path).unwrap();
        assert_eq!(migrated_again, 0);
        assert!(query_history_records_at(&transfer_path).unwrap().is_empty());
    }

    #[test]
    fn should_skip_path_excludes_mtool_app_data_databases() {
        let app_dir = crate::file_search::get_app_data_dir();
        assert!(crate::file_search::should_skip_path(&app_dir));
        assert!(crate::file_search::should_skip_path(&app_dir.join("mtool_index.db")));
        assert!(crate::file_search::should_skip_path(&app_dir.join("mtool_index.db-wal")));
        assert!(crate::file_search::should_skip_path(&app_dir.join("mtool_transfer.db-shm")));
    }
}
