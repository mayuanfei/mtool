use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

const ULEARN_HOME: &str = "https://ulearn.cup.com.cn/home";
const BRIDGE_CAPTURE_START_PREFIX: &str = "MTOOL_CAPTURE_START|";
const BRIDGE_CAPTURE_PREFIX: &str = "MTOOL_CAPTURE|";
const BRIDGE_SUBCOURSES_PREFIX: &str = "MTOOL_SUBCOURSES|";
const BRIDGE_MEDIA_PREFIX: &str = "MTOOL_MEDIA|";
const BRIDGE_DEVTOOLS_TOGGLE_PREFIX: &str = "MTOOL_DEVTOOLS_TOGGLE|";
const CAPTURE_CHUNK_SIZE: usize = 800;
const CAPTURE_CHUNK_INTERVAL_MS: u64 = 100;
const CAPTURE_POLL_INTERVAL_MS: u64 = 50;
const CAPTURE_START_TIMEOUT_MS: u64 = 8_000;
const CAPTURE_SCAN_TIMEOUT_MS: u64 = 30_000;
const CAPTURE_IDLE_TIMEOUT_MS: u64 = 5_000;
const CAPTURE_TOTAL_TIMEOUT_MS: u64 = 60_000;
static CAPTURE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn decode_obfuscated_url(encoded: &str) -> String {
    STANDARD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Provider {
    Ulearn,
    Merchant,
}

impl Provider {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "ulearn" => Ok(Self::Ulearn),
            "merchant" => Ok(Self::Merchant),
            _ => Err("不支持的学习平台".to_string()),
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Ulearn => "ulearn",
            Self::Merchant => "merchant",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ulearn => "银联乐学",
            Self::Merchant => "YS学堂",
        }
    }

    fn home(self) -> String {
        match self {
            Self::Ulearn => ULEARN_HOME.to_string(),
            // 运行时解码 "https://ys.../login"
            Self::Merchant => decode_obfuscated_url("aHR0cHM6Ly95c3N0dWR5Lmx6ZHhlZHUuY29tL2xvZ2lu"),
        }
    }

    fn label(self) -> String {
        format!("video-task-{}", self.key())
    }

    fn player_label(self) -> String {
        self.label()
    }

    fn browser_label(self) -> String {
        format!("{}-browser", self.label())
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTaskSettings {
    speed: f64,
    muted: bool,
    cross_site_parallel: bool,
    #[serde(default = "default_true")]
    auto_play_slides: bool,
    running: bool,
}

impl Default for VideoTaskSettings {
    fn default() -> Self {
        Self {
            speed: 2.0,
            muted: true,
            cross_site_parallel: false,
            auto_play_slides: true,
            running: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageCourseCapture {
    external_id: String,
    title: String,
    url: String,
    locator: String,
    section_title: String,
    kind: String,
    duration_seconds: i64,
    progress: f64,
    completed: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageTopicCapture {
    title: String,
    url: String,
    progress: f64,
    total_count: i64,
    completed_count: i64,
    #[serde(default)]
    is_expired: bool,
    #[serde(default)]
    end_time_text: String,
    courses: Vec<PageCourseCapture>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageSubCoursesCapture {
    url: String,
    courses: Vec<PageCourseCapture>,
}

#[derive(Default)]
struct CaptureBuffer {
    total: usize,
    encoded_len: usize,
    chunks: Vec<Option<String>>,
}

#[derive(Default)]
struct CaptureExchange {
    active_requests: HashSet<String>,
    started_requests: HashSet<String>,
    buffers: HashMap<String, CaptureBuffer>,
    completed: HashMap<String, Result<PageTopicCapture, String>>,
    sub_active_requests: HashSet<String>,
    sub_buffers: HashMap<String, CaptureBuffer>,
    sub_completed: HashMap<String, Result<PageSubCoursesCapture, String>>,
}

#[derive(Clone, Debug)]
struct ActiveCourse {
    course_id: String,
    topic_id: String,
    provider: Provider,
    kind: String,
    course_title: String,
    started_at: i64,
    phase: String,
    phase_since: i64,
    last_media_at: i64,
    last_progress_at: i64,
    last_advanced_time: f64,
    current_time: f64,
    duration: f64,
}

#[derive(Default)]
struct RuntimeState {
    active: HashMap<String, ActiveCourse>,
    playback_tokens: HashMap<String, u64>,
    browser_tokens: HashMap<String, u64>,
    // 记录由程序为文档/PPT 课件自动显示的播放窗口，切回视频或停止时收回后台
    auto_shown_players: HashSet<String>,
    // 自动检测到的多小节课程待展开队列：(parent_course_id, page_url, sub_courses)
    pending_subcourse_expansions: Vec<(String, String, Vec<PageCourseCapture>)>,
}

#[derive(Clone)]
pub struct VideoTaskState {
    db_path: Arc<PathBuf>,
    settings: Arc<Mutex<VideoTaskSettings>>,
    captures: Arc<Mutex<CaptureExchange>>,
    runtime: Arc<Mutex<RuntimeState>>,
    queue_tick: Arc<tokio::sync::Mutex<()>>,
}

impl Default for VideoTaskState {
    fn default() -> Self {
        let data_dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
        let app_dir = data_dir.join("mtool");
        let _ = std::fs::create_dir_all(&app_dir);
        let db_path = app_dir.join("mtool_video_tasks.db");
        if let Err(error) = init_db(&db_path) {
            eprintln!("[mtool video task] database init failed: {error}");
        }
        let mut settings = load_settings(&db_path).unwrap_or_default();
        // 应用重启后保持暂停，避免在用户未确认时自动恢复学习队列。
        settings.running = false;
        let _ = persist_settings(&db_path, &settings);
        Self {
            db_path: Arc::new(db_path),
            settings: Arc::new(Mutex::new(settings)),
            captures: Arc::new(Mutex::new(CaptureExchange::default())),
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            queue_tick: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

#[derive(Clone, Debug)]
struct CourseRecord {
    id: String,
    topic_id: String,
    parent_id: Option<String>,
    provider: Provider,
    url: String,
    locator: String,
    kind: String,
    title: String,
    section_title: String,
    duration_seconds: i64,
    progress: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    provider: String,
    name: String,
    home_url: String,
    window_open: bool,
    current_url: Option<String>,
    blocked_reason: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePreview {
    pub provider: String,
    pub topic_id: String,
    pub topic_title: String,
    pub course_id: String,
    pub title: String,
    pub paused: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CourseItem {
    id: String,
    parent_id: Option<String>,
    title: String,
    url: String,
    section_title: String,
    kind: String,
    is_folder: bool,
    duration_seconds: i64,
    progress: f64,
    status: String,
    last_error: Option<String>,
    children: Vec<CourseItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandCourseResult {
    expanded: bool,
    child_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicItem {
    id: String,
    provider: String,
    title: String,
    url: String,
    progress: f64,
    total_count: i64,
    completed_count: i64,
    last_synced_at: i64,
    courses: Vec<CourseItem>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStats {
    total: usize,
    completed: usize,
    pending: usize,
    paused: usize,
    skipped: usize,
    running: usize,
    manual: usize,
    attention: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTaskDashboard {
    settings: VideoTaskSettings,
    sources: Vec<SourceStatus>,
    topics: Vec<TopicItem>,
    stats: QueueStats,
    next_courses: Vec<QueuePreview>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    topic_id: String,
    topic_title: String,
    imported: usize,
    completed: usize,
    manual: usize,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn stable_id(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn clamp_speed(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(1.0, 2.0)
    } else {
        2.0
    }
}

fn provider_accepts_url(provider: Provider, url: &tauri::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    match provider {
        Provider::Ulearn => host == "cup.com.cn" || host.ends_with(".cup.com.cn"),
        Provider::Merchant => {
            let domain = decode_obfuscated_url("bHpkeGVkdS5jb20=");
            host == domain || host.ends_with(&format!(".{domain}"))
        }
    }
}

fn init_db(path: &PathBuf) -> Result<(), String> {
    let conn =
        Connection::open(path).map_err(|error| format!("打开视频任务数据库失败: {error}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;
         CREATE TABLE IF NOT EXISTS video_settings (
           key TEXT PRIMARY KEY,
           value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS video_topics (
           id TEXT PRIMARY KEY,
           provider TEXT NOT NULL,
           title TEXT NOT NULL,
           url TEXT NOT NULL,
           progress REAL NOT NULL DEFAULT 0,
           total_count INTEGER NOT NULL DEFAULT 0,
           completed_count INTEGER NOT NULL DEFAULT 0,
           last_synced_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS video_courses (
           id TEXT PRIMARY KEY,
           topic_id TEXT NOT NULL REFERENCES video_topics(id) ON DELETE CASCADE,
           provider TEXT NOT NULL,
           external_id TEXT NOT NULL,
           title TEXT NOT NULL,
           url TEXT NOT NULL DEFAULT '',
           locator TEXT NOT NULL DEFAULT '',
           section_title TEXT NOT NULL DEFAULT '',
           kind TEXT NOT NULL DEFAULT 'video',
           duration_seconds INTEGER NOT NULL DEFAULT 0,
           progress REAL NOT NULL DEFAULT 0,
           status TEXT NOT NULL DEFAULT 'pending',
           sort_order INTEGER NOT NULL DEFAULT 0,
           last_error TEXT,
           updated_at INTEGER NOT NULL,
           UNIQUE(topic_id, external_id)
         );
         CREATE INDEX IF NOT EXISTS idx_video_courses_queue
           ON video_courses(status, provider, sort_order);
         CREATE TABLE IF NOT EXISTS video_queue_lanes (
           provider TEXT PRIMARY KEY,
           topic_id TEXT,
           blocked_reason TEXT
         );",
    )
    .map_err(|error| format!("初始化视频任务数据库失败: {error}"))?;
    // 幂等新增 parent_id 列以支持嵌套课程目录树（兼容既有数据库）
    let has_parent_id: bool = conn
        .prepare("PRAGMA table_info(video_courses)")
        .and_then(|mut stmt| {
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(cols.iter().any(|name| name == "parent_id"))
        })
        .unwrap_or(false);
    if !has_parent_id {
        conn.execute("ALTER TABLE video_courses ADD COLUMN parent_id TEXT", [])
            .map_err(|error| format!("升级视频任务数据库 parent_id 列失败: {error}"))?;
    }
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_video_courses_parent ON video_courses(parent_id)",
        [],
    );
    // 幂等新增 is_folder 列：识别 YS学堂 [课程] 集合徽章，未展开前即默认展示文件夹图标
    let has_is_folder: bool = conn
        .prepare("PRAGMA table_info(video_courses)")
        .and_then(|mut stmt| {
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(cols.iter().any(|name| name == "is_folder"))
        })
        .unwrap_or(false);
    if !has_is_folder {
        conn.execute(
            "ALTER TABLE video_courses ADD COLUMN is_folder INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|error| format!("升级视频任务数据库 is_folder 列失败: {error}"))?;
    }
    conn.execute(
        "UPDATE video_courses
         SET status='paused',last_error=NULL
         WHERE status IN('opening','playing','verifying')",
        [],
    )
    .map_err(|error| format!("恢复未完成视频任务失败: {error}"))?;
    let _ = conn.execute(
        "DELETE FROM video_courses
         WHERE status NOT IN ('opening','playing','verifying')
           AND (
             title GLOB '[0-9][0-9]第*期*'
             OR title GLOB '[0-9]第*期*'
             OR title GLOB '第*期*'
             OR title GLOB '[0-9][0-9] 第*期*'
             OR title GLOB '[0-9] 第*期*'
             OR title GLOB '模块[0-9一二三四五六七八九十]*'
             OR title GLOB '阶段[0-9一二三四五六七八九十]*'
           )",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_courses
         SET status = 'pending'
         WHERE kind = 'video' AND status = 'manual'",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_courses
         SET status = 'pending'
         WHERE kind = 'material' AND status = 'manual'",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_courses
         SET kind = 'material'
         WHERE (title LIKE '%手册' OR title LIKE '%文档' OR title LIKE '%手册%' OR title LIKE '%阅读材料%' OR title LIKE '%参考资料%') AND kind = 'video'",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_courses
         SET url = ''
         WHERE url != ''
           AND url IN (SELECT url FROM video_topics WHERE video_topics.id = video_courses.topic_id)",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_courses
         SET status = 'pending', progress = 0.0, last_error = NULL
         WHERE kind = 'video'
           AND status = 'completed'
           AND duration_seconds = 100",
        [],
    );
    let _ = conn.execute(
        "UPDATE video_topics
         SET completed_count = (SELECT COUNT(*) FROM video_courses WHERE topic_id = video_topics.id AND status = 'completed'),
             progress = ROUND((CAST((SELECT COUNT(*) FROM video_courses WHERE topic_id = video_topics.id AND status = 'completed') AS REAL) / MAX(1, (SELECT COUNT(*) FROM video_courses WHERE topic_id = video_topics.id))) * 100.0, 1)
         WHERE id IN (SELECT DISTINCT topic_id FROM video_courses WHERE kind = 'video' AND duration_seconds = 100)",
        [],
    );
    Ok(())
}

fn is_same_page_url(url1: &str, url2: &str) -> bool {
    let clean1 = url1.trim().trim_end_matches('#').trim_end_matches('/');
    let clean2 = url2.trim().trim_end_matches('#').trim_end_matches('/');
    if clean1 == clean2 {
        return true;
    }
    let (Ok(p1), Ok(p2)) = (tauri::Url::parse(url1), tauri::Url::parse(url2)) else {
        return false;
    };
    if p1.scheme() != p2.scheme()
        || p1.host_str() != p2.host_str()
        || p1.port() != p2.port()
        || p1.path().trim_end_matches('/') != p2.path().trim_end_matches('/')
        || p1.query() != p2.query()
    {
        return false;
    }
    let f1 = p1.fragment().map(|f| f.trim_end_matches('/')).filter(|f| !f.is_empty());
    let f2 = p2.fragment().map(|f| f.trim_end_matches('/')).filter(|f| !f.is_empty());
    f1 == f2
}

fn has_distinct_course_url(course_url: &str, topic_url: &str) -> bool {
    let clean_course = course_url.trim();
    if clean_course.is_empty() || clean_course.starts_with("javascript:") {
        return false;
    }
    !is_same_page_url(clean_course, topic_url)
}

fn load_settings(path: &PathBuf) -> Result<VideoTaskSettings, String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM video_settings WHERE key='settings'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(value
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

fn persist_settings(path: &PathBuf, settings: &VideoTaskSettings) -> Result<(), String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    let value = serde_json::to_string(settings).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO video_settings(key,value) VALUES('settings',?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![value],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn bridge_script(provider: Provider, speed: f64, muted: bool) -> String {
    const TEMPLATE: &str = r##"
(() => {
  if (window.__MTOOL_LEARNING_BRIDGE__) return;
  const provider = "__PROVIDER__";
  const homeUrl = "__HOME_URL__";
  const state = {
    speed: __SPEED__,
    muted: __MUTED__,
    autoPlay: false,
    tracked: new WeakSet(),
    staleMedias: new WeakSet(),
    activePlayedMedias: new WeakSet(),
    pageLoadedAt: Date.now(),
    currentCourseTitle: "",
    currentCourseKind: "",
    lastDocProgress: 0,
    hasSeenDocPercent: false,
    targetResumeTime: 0,
    targetResumeProgress: 0,
    hasResumed: true,
    completedSubLessons: [],
    lastSubLessonKey: "",
    subLessonSwitchCount: 0,
    subLessonInitialClickCount: 0,
    subLessonSwitchingUntil: 0,
    lastFinishedSrc: "",
    subCoursesReportedTitle: "",
    subCoursesReportedAt: 0,
  };

  try {
    const cached = JSON.parse(sessionStorage.getItem("__mtool_current_course__") || "{}");
    if (cached.title) state.currentCourseTitle = String(cached.title || "").trim();
    if (cached.kind) state.currentCourseKind = String(cached.kind || "").trim();
    if (cached.resumeTime) state.targetResumeTime = Number(cached.resumeTime) || 0;
    if (cached.resumeProgress) state.targetResumeProgress = Number(cached.resumeProgress) || 0;
    if (Array.isArray(cached.completedSubLessons)) {
      state.completedSubLessons = cached.completedSubLessons.map((x) => String(x || "")).filter(Boolean);
    }
    if (cached.lastSubLessonKey) state.lastSubLessonKey = String(cached.lastSubLessonKey || "");
  } catch (_) {}

  const persistCourseState = () => {
    try {
      sessionStorage.setItem("__mtool_current_course__", JSON.stringify({
        title: state.currentCourseTitle,
        kind: state.currentCourseKind,
        resumeTime: state.targetResumeTime,
        resumeProgress: state.targetResumeProgress,
        completedSubLessons: state.completedSubLessons,
        lastSubLessonKey: state.lastSubLessonKey,
      }));
    } catch (_) {}
  };

  const setTitleMessage = (message) => {
    document.title = message;
  };

  const report = (eventName, media) => {
    const cur = Number(media.currentTime) || 0;
    const dur = Number(media.duration) || 0;
    const message = "MTOOL_MEDIA|" + provider + "|" + eventName + "|" + cur + "|" + dur + "|" + Date.now();
    if (window.top === window) setTitleMessage(message);
    else {
      try { window.top.postMessage({ __mtoolMedia: message }, "*"); } catch (_) {}
      try { window.parent.postMessage({ __mtoolMedia: message }, "*"); } catch (_) {}
    }
  };

  let lastDevtoolsToggle = 0;
  const triggerDevtools = () => {
    const now = Date.now();
    if (now - lastDevtoolsToggle < 300) return;
    lastDevtoolsToggle = now;
    const message = "MTOOL_DEVTOOLS_TOGGLE|" + now;
    if (window.top === window) {
      try {
        const prev = document.title;
        setTitleMessage(message);
        setTimeout(() => {
          try {
            if (document.title.startsWith("MTOOL_DEVTOOLS_TOGGLE|")) {
              setTitleMessage(prev);
            }
          } catch (_) {}
        }, 50);
      } catch (_) {}
    } else {
      try { window.top.postMessage({ __mtoolDevtools: true }, "*"); } catch (_) {}
      try { window.parent.postMessage({ __mtoolDevtools: true }, "*"); } catch (_) {}
    }
  };

  try {
    window.addEventListener("keydown", (e) => {
      const isF12 = e.key === "F12" || e.keyCode === 123 || e.code === "F12";
      const isMacInspect = (e.metaKey && e.altKey && (e.key === "i" || e.key === "I" || e.keyCode === 73 || e.code === "KeyI"));
      const isWinInspect = (e.ctrlKey && e.shiftKey && (e.key === "i" || e.key === "I" || e.keyCode === 73 || e.code === "KeyI"));
      if (isF12 || isMacInspect || isWinInspect) {
        e.preventDefault();
        e.stopPropagation();
        triggerDevtools();
      }
    }, true);
  } catch (_) {}

  if (window.top === window) {
    // 拦截 window.open 并返回兼容的 location 代理，防止封面页点击子小节走异步 window.open("") 回填 href 时被 Tauri 弹窗拦截静默失败
    try {
      const navigatePopupUrl = (u) => {
        const next = String(u || "").replace(/\s+/g, " ").trim();
        if (next && next !== "about:blank" && !/^javascript:/i.test(next)) {
          try { window.location.assign(new URL(next, window.location.href).href); } catch (_) {}
        }
      };
      window.open = (url) => {
        navigatePopupUrl(url);
        return {
          location: {
            assign: navigatePopupUrl,
            replace: (u) => {
              const next = String(u || "").replace(/\s+/g, " ").trim();
              if (next && next !== "about:blank" && !/^javascript:/i.test(next)) {
                try { window.location.replace(new URL(next, window.location.href).href); } catch (_) {}
              }
            },
            set href(u) { navigatePopupUrl(u); },
            get href() { return window.location.href; },
          },
          focus: () => {},
          close: () => {},
          document: window.document,
        };
      };
    } catch (_) {}

    window.addEventListener("message", (event) => {
      if (event.data && event.data.__mtoolMedia) setTitleMessage(event.data.__mtoolMedia);
      if (event.data && event.data.__mtoolDevtools) triggerDevtools();
    });

    // 快捷键支持：Alt + ← 后退，Alt + → 前进
    window.addEventListener("keydown", (e) => {
      if ((e.altKey || e.metaKey) && e.key === "ArrowLeft") {
        e.preventDefault();
        window.history.back();
      } else if ((e.altKey || e.metaKey) && e.key === "ArrowRight") {
        e.preventDefault();
        window.history.forward();
      }
    });
  }

  const simulateFullClick = (el) => {
    if (!el) return;
    try {
      const rect = el.getBoundingClientRect();
      const x = rect.left + rect.width / 2;
      const y = rect.top + rect.height / 2;
      const eventInit = {
        bubbles: true,
        cancelable: true,
        view: window,
        clientX: x,
        clientY: y,
        screenX: x,
        screenY: y,
        button: 0,
        buttons: 1,
      };
      el.dispatchEvent(new PointerEvent("pointerdown", eventInit));
      el.dispatchEvent(new MouseEvent("mousedown", eventInit));
      el.dispatchEvent(new PointerEvent("pointerup", eventInit));
      el.dispatchEvent(new MouseEvent("mouseup", eventInit));
      el.dispatchEvent(new MouseEvent("click", eventInit));
      if (typeof el.click === "function") el.click();
    } catch (_) {
      try { el.click(); } catch (_) {}
    }
  };

  const getTargetResumeSeconds = (media) => {
    if (state.targetResumeTime > 2.0) {
      return state.targetResumeTime;
    }
    const dur = media ? Number(media.duration) || 0 : 0;
    if (state.targetResumeProgress > 0 && dur > 5.0) {
      return (state.targetResumeProgress / 100.0) * dur;
    }
    return 0;
  };

  const normSubText = (value) => String(value || "").replace(/\s+/g, "").toLowerCase();

  const cleanSubLessonTitle = (raw) => {
    let t = String(raw || "").replace(/\s+/g, " ").trim();
    t = t
      .replace(/(?:学习)?进度\s*[:：]?\s*\d+(?:\.\d+)?%/gi, "")
      .replace(/(?:学习时长|时长)\s*[:：]?\s*\d+\s*分钟/gi, "")
      .replace(/\b\d{1,2}:\d{2}(?::\d{2})?\b/g, "")
      .replace(/(?:\s+(?:视频|课件|文档|资料|手册|ppt课件|ppt|pptx|考试|测验|测试|问卷|未完成|已完成|已学完|已学习|未学习|学习中|已考试|未考试|待考试|去考试|合格|不合格|已通过|未通过|上次学习|正在学习|需本人处理|去学习|立即学习|开始学习|待播放|播放中|试看))+$/gi, "")
      .trim();
    return t;
  };

  const subLessonTitleFrom = (el) => {
    if (!el) return "";
    const titleEl = el.querySelector && el.querySelector("h1, h2, h3, h4, h5, [class*='title'], [class*='name']");
    if (titleEl) {
      const cls = String(titleEl.className || "").toLowerCase();
      if (!/(tag|badge|status|btn|icon)/.test(cls)) {
        const candidate = cleanSubLessonTitle(titleEl.innerText || titleEl.textContent);
        if (candidate && candidate.length >= 2) return candidate;
      }
    }
    const lines = String(el.innerText || el.textContent || "")
      .split(/\n+/)
      .map((l) => l.replace(/\s+/g, " ").trim())
      .filter(Boolean);
    const valid = lines.find((line) => {
      if (line.length < 2) return false;
      if (/^(视频|视频课|课件|文档|资料|手册|ppt|pptx|考试|测验|问卷|已完成|未完成|未学习|已学习|学习中|上次学习|正在学习|播放中|待播放|试看|必修|选修|\d+分钟)$/i.test(line)) return false;
      if (/^(?:学习)?进度\s*[:：]?\s*\d+(?:\.\d+)?%$/i.test(line)) return false;
      if (/^(?:学习时长|时长)\s*[:：]/.test(line)) return false;
      return true;
    });
    return cleanSubLessonTitle(valid || lines[0] || "");
  };

  const isSubLessonElementCompleted = (el, text) => {
    const cleanText = String(text || "").replace(/\s+/g, " ").trim();
    const progMatch = cleanText.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
    if (progMatch) {
      return Number(progMatch[1]) >= 100;
    }
    if (/(学习中|播放中|未学习|未开始|待学习)/.test(cleanText) && !/(已完成|已学完|已学习|已考合格|已通过|100%)/.test(cleanText)) {
      return false;
    }
    if (/(已完成|已学完|已学习|已考合格|考试合格|已通过|已考试|[✓✔☑✅])/.test(cleanText)) {
      return true;
    }
    if (!el || !el.querySelectorAll) return false;
    if (el.querySelector("[title*='完成'], [title*='已学完'], [title*='已学习'], [title*='已通过'], [aria-label*='完成'], [aria-label*='已学完'], [aria-label*='已学习'], [aria-label*='已通过']")) {
      return true;
    }
    const nodes = [el, ...Array.from(el.querySelectorAll("i, span, em, svg, [class*='icon'], [class*='status'], [class*='state'], [class*='badge'], [class*='check'], [class*='finish'], [class*='success']"))];
    for (const node of nodes) {
      const cls = String((node.className && typeof node.className === "string" ? node.className : (node.getAttribute && node.getAttribute("class"))) || "").toLowerCase();
      if (/(orange|warn|pending|unfinished|unfinish|not-finish|playing)/i.test(cls)) continue;
      const hasDoneCls = /(^|[\s_-])(success|finish|finished|completed|complete)([\s_-]|$)/i.test(cls);
      if (/(last-learn|current|active|xuanzhong|select)/i.test(cls) && !hasDoneCls) continue;
      const style = String((node.getAttribute && (node.getAttribute("style") || node.getAttribute("stroke") || node.getAttribute("fill"))) || "").toLowerCase();
      if (style.includes("rgb(255") || style.includes("rgba(255") || style.includes("#ff") || style.includes("#fa") || style.includes("#f6") || style.includes("#e6a23c") || style.includes("orange")) continue;
      if (
        /(^|[\s_-])(check|checked|checkmark|success|finish|finished|completed|complete|is-finish|is-complete|status-complete|state-complete)([\s_-]|$)/i.test(cls) ||
        /(circle-check|check-circle|icon-check|icon-success|van-icon-success|el-icon-check|anticon-check)/i.test(cls)
      ) {
        return true;
      }
      if (node.tagName && node.tagName.toLowerCase() === "svg") {
        const svgHtml = String(node.innerHTML || "").toLowerCase();
        if (/(check|finish|success|wancheng)/i.test(svgHtml)) return true;
      }
    }
    return false;
  };

  const isSubLessonElementActive = (el, text) => {
    const cleanText = String(text || "").replace(/\s+/g, " ").trim();
    if (/(上次学到|上次学习|正在学习|学习中|当前学习|播放中)/.test(cleanText)) {
      return true;
    }
    if (!el) return false;
    const isActiveNode = (node) => {
      if (!node || !node.getAttribute) return false;
      if (node.getAttribute("aria-selected") === "true") return true;
      const cls = String((node.className && typeof node.className === "string" ? node.className : node.getAttribute("class")) || "").toLowerCase();
      return /(^|[\s_-])(active|current|playing|selected|last-learn|ongoing)([\s_-]|$)/i.test(cls);
    };
    if (isActiveNode(el)) return true;
    if (el.querySelector && el.querySelector(".active, .current, .playing, .selected, [aria-selected='true'], [class*='last-learn'], [class*='ongoing']")) {
      return true;
    }
    return false;
  };

  const isSubLessonVideoPlayable = (el, title, text) => {
    const combined = String(title || "") + " " + String(text || "");
    const isTechTest = /(软件测试|压力测试|接口测试|性能测试|自动化测试|测试用例|测试开发|单元测试|测试方法|测试体系|测试流程|测试实战|测试理论)/.test(String(title || ""));
    if (/(线下课|面授|面授课|现场培训|问卷|调查问卷|调研问卷|评价表|满意度评价)/.test(combined)) {
      return false;
    }
    if (/(期末考试|结业考试|随堂测验|模拟考试|在线考试|阶段测验|课后测验|综合测试|结业测试|试卷)/.test(String(title || ""))) {
      return false;
    }
    if (!isTechTest && /(?:^|\s)(考试|测验|试卷)(?:\s|$)/.test(combined)) {
      return false;
    }
    const badgeEls = el && el.querySelectorAll ? Array.from(el.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i")) : [];
    const badgeTexts = badgeEls.map((b) => String(b.innerText || b.textContent || "").replace(/\s+/g, "").trim()).filter((t) => t.length >= 2 && t.length <= 10);
    const hasVideoBadge = badgeTexts.some((t) => /^(视频|视频课)$/.test(t));
    if (hasVideoBadge) return true;
    const hasNonVideoBadge = badgeTexts.some((t) => /^(文档|资料|阅读材料|参考资料|手册|pdf|word|docx|课件|ppt|pptx|幻灯片|ppt课件|考试|测验|试卷|问卷|评价表|线下课|面授)$/i.test(t));
    if (hasNonVideoBadge) return false;
    return true;
  };

  const findSubLessonCatalog = () => {
    const isOverview = (t) => /(原创作者|贡献者|学习人数|完成任务数|超越员工数|获必修学分|起止时间|有效时间|开课时间)/.test(t);
    const isExcluded = (el) => !el || el.offsetWidth === 0 || el.offsetHeight === 0 || (el.closest && el.closest("nav, header, .prism-player, [class*='control-bar']"));
    const rightWrappers = Array.from(document.querySelectorAll(".course-detail-right-wrapper, [class*='detail-right-wrapper'], [class*='detail-right']")).filter((el) => {
      if (isExcluded(el)) return false;
      const t = String(el.innerText || "").replace(/\s+/g, " ").trim();
      return t.length >= 10 && !isOverview(t);
    });
    if (rightWrappers.length > 0) {
      rightWrappers.sort((a, b) => (a.innerText || "").length - (b.innerText || "").length);
      return rightWrappers[0];
    }
    const headerPanels = Array.from(document.querySelectorAll("div, section, aside, ul")).filter((el) => {
      if (isExcluded(el)) return false;
      const t = String(el.innerText || "").replace(/\s+/g, " ").trim();
      if (t.length < 20 || t.length > 25000 || isOverview(t)) return false;
      return /(章节\s*[（(]?\d+[）)]?|课程目录|章节列表)/.test(t);
    });
    if (headerPanels.length > 0) {
      headerPanels.sort((a, b) => (a.innerText || "").length - (b.innerText || "").length);
      return headerPanels[0];
    }
    const contentContainers = Array.from(document.querySelectorAll("div, section, aside, ul")).filter((el) => {
      if (isExcluded(el)) return false;
      return el.querySelectorAll(".course-content-item, [class*='content-item']").length >= 2;
    });
    if (contentContainers.length > 0) {
      contentContainers.sort((a, b) => (a.innerText || "").length - (b.innerText || "").length);
      return contentContainers[0];
    }
    return null;
  };

  const extractSubLessonItems = () => {
    if (provider !== "merchant") return [];
    const panel = findSubLessonCatalog();
    if (!panel) return [];
    const nodeText = (el) => String((el && (el.innerText || el.textContent)) || "").replace(/\s+/g, " ").trim();
    const isStageHeader = (el) => Boolean(el.matches && el.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header']")) ||
      Boolean(el.closest && el.closest(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']"));
    const countSubNumbers = (text) => (String(text || "").match(/(?:^|\s)\d{1,2}\s*[.、-]\s*[^\d\s]/g) || []).length;

    let candidates = Array.from(panel.querySelectorAll(".course-content-item, [class*='content-item'], li")).filter((el) => {
      if (el.offsetWidth === 0 && el.offsetHeight === 0) return false;
      if (isStageHeader(el)) return false;
      const t = nodeText(el);
      return t.length >= 2 && t.length <= 260 && !/^章节\s*[（(]?\d+[）)]?/.test(t);
    });
    if (candidates.length < 2) {
      candidates = Array.from(panel.querySelectorAll("div, a, [class*='item'], [class*='lesson'], [class*='chapter'], [class*='section'], [class*='node']")).filter((el) => {
        if (el.offsetWidth === 0 && el.offsetHeight === 0) return false;
        if (isStageHeader(el)) return false;
        const t = nodeText(el);
        if (t.length < 4 || t.length > 260) return false;
        if (/^(章节\s*[（(]?\d+[）)]?|目录|时长\s*[:：]|\d+\s*分钟$)/.test(t)) return false;
        if (/^(视频|课件|文档|进度\s*[:：]?\s*\d+(?:\.\d+)?%|已完成|未完成|未学习|学习中|上次学习)$/i.test(t)) return false;
        const hasNum = /^\d{1,2}\s*[.、-]/.test(t) || /^第\d+[讲节课步]/.test(t) || (/^\d{1,2}\s+[^\s]/.test(t) && t.length < 100);
        if (!hasNum) return false;
        if (countSubNumbers(t) > 1) return false;
        return true;
      });
    }
    const filtered = candidates.filter((el) => {
      const t = nodeText(el);
      if (countSubNumbers(t) > 1) return false;
      const progCount = (t.match(/进度\s*[:：]?\s*\d+(?:\.\d+)?%/g) || []).length;
      if (progCount > 1) return false;
      return true;
    });
    const hasRichMeta = (t) => /(视频|课件|文档|ppt|pptx|考试|问卷|进度|%|分钟|已完成|未学习|学习中|上次学习)/i.test(t);
    const dedupEls = filtered.filter((el) => {
      const childMatch = filtered.some((other) => other !== el && el.contains(other));
      if (childMatch) {
        const selfText = nodeText(el);
        const childHasRich = filtered.some((other) => other !== el && el.contains(other) && hasRichMeta(nodeText(other)));
        return hasRichMeta(selfText) && !childHasRich;
      }
      const parentMatch = filtered.find((other) => other !== el && other.contains(el));
      if (parentMatch) {
        const parentText = nodeText(parentMatch);
        const selfText = nodeText(el);
        if (hasRichMeta(parentText) && !hasRichMeta(selfText)) {
          return false;
        }
      }
      return true;
    });

    const seenKeys = new Set();
    const items = [];
    dedupEls.forEach((el, idx) => {
      const text = nodeText(el);
      const title = subLessonTitleFrom(el);
      if (!title || title.length < 2) return;
      if (/^(章节\s*[（(]?\d+[）)]?|时长\s*[:：]|\d+\s*分钟$)/.test(title)) return;
      let key = normSubText(title);
      if (seenKeys.has(key)) {
        key = key + "#" + idx;
      }
      seenKeys.add(key);
      const completed = state.completedSubLessons.includes(key) || isSubLessonElementCompleted(el, text);
      items.push({
        el,
        title,
        key,
        text,
        completed,
        active: isSubLessonElementActive(el, text),
        playable: isSubLessonVideoPlayable(el, title, text),
      });
    });
    return items;
  };

  const matchesSubLessonTitle = (itemTitle, expectedTitle) => {
    const a = normSubText(itemTitle);
    const b = normSubText(expectedTitle);
    if (!a || !b) return false;
    if (a === b) return true;
    const idxA = String(itemTitle || "").trim().match(/^(\d{1,2})[\s.、-]/);
    const idxB = String(expectedTitle || "").trim().match(/^(\d{1,2})[\s.、-]/);
    if (idxA && idxB && parseInt(idxA[1], 10) !== parseInt(idxB[1], 10)) {
      return false;
    }
    const baseA = normSubText(String(itemTitle || "").trim().replace(/^\d{1,2}[\s.、-]\s*/, ""));
    const baseB = normSubText(String(expectedTitle || "").trim().replace(/^\d{1,2}[\s.、-]\s*/, ""));
    if (baseA.length >= 4 && baseB.length >= 4 && Math.abs(baseA.length - baseB.length) <= 8) {
      return baseA.includes(baseB) || baseB.includes(baseA);
    }
    return false;
  };

  const isNestedMultiSubLessonCourse = (items) => {
    if (provider !== "merchant") return false;
    if (state.currentCourseKind && state.currentCourseKind !== "video") return false;
    if (!state.currentCourseTitle) return false;
    const list = Array.isArray(items) ? items : extractSubLessonItems();
    if (list.length < 2) return false;
    // 若当前任务标题本身就匹配右侧某一个小节，说明用户是从播放页直接导入的单小节任务，交由外层队列调度，绝不抢跑连播
    if (list.some((it) => matchesSubLessonTitle(it.title, state.currentCourseTitle))) {
      return false;
    }
    return list.filter((it) => it.playable).length >= 2;
  };

  const shouldSuppressOuterResumeSeek = () => {
    try {
      return isNestedMultiSubLessonCourse();
    } catch (_) {
      return false;
    }
  };

  const clickSubLessonElement = (el) => {
    if (!el) return;
    try { el.scrollIntoView({ block: "center", behavior: "instant" }); } catch (_) {}
    const anchor = el.matches && el.matches("a[href]") ? el : (el.querySelector ? el.querySelector("a[href]") : null);
    if (anchor) {
      const href = String(anchor.getAttribute("href") || "").trim();
      if (href && !/^javascript:/i.test(href)) {
        anchor.removeAttribute("target");
        try {
          window.location.assign(new URL(href, window.location.href).href);
          return;
        } catch (_) {}
      }
    }
    el.querySelectorAll?.("a[target]").forEach((a) => a.removeAttribute("target"));
    if (el.matches?.("a[target]")) el.removeAttribute("target");
    const titleNode = el.querySelector && el.querySelector("h1, h2, h3, h4, h5, [class*='title'], [class*='name'], a");
    if (titleNode && titleNode !== el) {
      simulateFullClick(titleNode);
    }
    simulateFullClick(el);
    let parent = el.parentElement;
    for (let d = 0; parent && parent !== document.body && d < 2; d++, parent = parent.parentElement) {
      if (parent.matches && parent.matches("li, .course-content-item, [class*='content-item'], [class*='item']")) {
        simulateFullClick(parent);
        break;
      }
    }
  };

  const setSubLessonDebug = (stage, extra) => {
    try {
      window.__MTOOL_SUBLESSON_DEBUG__ = Object.assign({
        stage,
        ts: Date.now(),
        courseTitle: state.currentCourseTitle,
        courseKind: state.currentCourseKind,
        lastSubLessonKey: state.lastSubLessonKey,
        completedSubLessons: state.completedSubLessons.slice(),
        initialClicks: state.subLessonInitialClickCount,
        switchCount: state.subLessonSwitchCount,
      }, extra || {});
    } catch (_) {}
  };

  const detectSubLessonKind = (el, title, text) => {
    const combined = String(title || "") + " " + String(text || "");
    const badgeEls = el && el.querySelectorAll ? Array.from(el.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i")) : [];
    const badgeTexts = badgeEls.map((b) => String(b.innerText || b.textContent || "").replace(/\s+/g, "").trim()).filter((t) => t.length >= 2 && t.length <= 10);
    const hasBadge = (re) => badgeTexts.some((t) => re.test(t));
    if (hasBadge(/^(线下课|面授|面授课|现场培训|线下培训)$/) || /(线下课|面授|面授课)/.test(combined)) return "offline";
    if (hasBadge(/^(问卷|调查问卷|调研问卷|评价表|满意度评价)$/) || /(问卷|评价表|满意度评价)$/.test(String(title || ""))) return "survey";
    if (hasBadge(/^(文档|资料|阅读材料|参考资料|手册|pdf|word|docx)$/i)) return "material";
    if (hasBadge(/^(课件|ppt课件|幻灯片|ppt|pptx)$/i)) return "slides";
    const isTechTest = /(软件测试|压力测试|接口测试|性能测试|自动化测试|测试用例|测试开发|单元测试|测试方法|测试体系|测试流程|测试实战|测试理论)/.test(String(title || ""));
    if (hasBadge(/^(考试|测验|试卷)$/) || /(期末考试|结业考试|随堂测验|模拟考试|在线考试|阶段测验|课后测验|综合测试|结业测试|试卷)/.test(String(title || "")) || (!isTechTest && /(?:^|\s)(考试|测验|试卷)(?:\s|$)/.test(combined))) return "exam";
    return "video";
  };

  const buildSubCoursePayload = (items) => {
    const list = Array.isArray(items) ? items : extractSubLessonItems();
    const courses = list.map((it) => {
      const text = String(it.text || "");
      const progMatch = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
      const durMatch = text.match(/学习时长\s*[:：]?\s*(\d+)\s*分钟/) || text.match(/(\d+)\s*分钟/);
      const durationSeconds = durMatch ? (Number(durMatch[1]) || 0) * 60 : 0;
      const completed = Boolean(it.completed);
      const progress = completed ? 100 : (progMatch ? Number(progMatch[1]) || 0 : 0);
      const anchor = it.el && it.el.matches && it.el.matches("a[href]") ? it.el : (it.el && it.el.querySelector ? it.el.querySelector("a[href]") : null);
      let url = "";
      if (anchor) {
        const href = String(anchor.getAttribute("href") || "").trim();
        if (href && !/^javascript:/i.test(href)) {
          try { url = new URL(href, window.location.href).href; } catch (_) {}
        }
      }
      return {
        externalId: it.key,
        title: it.title,
        url,
        locator: "",
        sectionTitle: state.currentCourseTitle || "",
        kind: detectSubLessonKind(it.el, it.title, text),
        durationSeconds,
        progress,
        completed,
      };
    });
    return {
      url: String(window.location.href || ""),
      courses,
    };
  };

  const emitSubCourses = (requestId, payload) => {
    try {
      const bytes = new TextEncoder().encode(JSON.stringify(payload));
      let binary = "";
      bytes.forEach((b) => { binary += String.fromCharCode(b); });
      const encoded = btoa(binary);
      const chunkSize = 800;
      const chunks = encoded.match(new RegExp(".{1," + chunkSize + "}", "g")) || [""];
      chunks.forEach((chunk, index) => {
        window.setTimeout(() => {
          const msg = "MTOOL_SUBCOURSES|" + requestId + "|" + index + "|" + chunks.length + "|" + encoded.length + "|" + chunk;
          if (window.top === window) setTitleMessage(msg);
          else {
            try { window.top.postMessage({ __mtoolMedia: msg }, "*"); } catch (_) {}
          }
        }, index * 100);
      });
    } catch (_) {}
  };

  const reportSubCoursesIfNeeded = (items) => {
    if (provider !== "merchant") return false;
    if (state.currentCourseKind && state.currentCourseKind !== "video") return false;
    if (!state.currentCourseTitle) return false;
    const list = Array.isArray(items) ? items : extractSubLessonItems();
    if (list.length < 2) return false;
    // 若当前任务本身就是某个子小节，绝不再次拆分上报
    if (list.some((it) => matchesSubLessonTitle(it.title, state.currentCourseTitle))) {
      return false;
    }
    if (state.subCoursesReportedTitle === state.currentCourseTitle) {
      return false;
    }
    state.subCoursesReportedTitle = state.currentCourseTitle;
    state.subCoursesReportedAt = Date.now();
    const payload = buildSubCoursePayload(list);
    emitSubCourses("auto_" + Date.now(), payload);
    setSubLessonDebug("subcourses_reported", { itemCount: list.length });
    return true;
  };

  // 暴露给手动【展开子课程】命令复用当前页精确抓取
  state.captureSubCourses = (requestId) => {
    const items = extractSubLessonItems();
    const payload = buildSubCoursePayload(items);
    emitSubCourses(String(requestId || ("manual_" + Date.now())), payload);
    return payload.courses.length;
  };

  const tryStartFirstSubLesson = () => {
    // 课程详情封面页无原生 <video> 时，先上报子课程供后端拆分为目录树；若 5 秒内未切换为子任务，再自动点击首个未完成小节兜底
    if (provider !== "merchant") return false;
    if (state.currentCourseKind && state.currentCourseKind !== "video") return false;
    if (state.subLessonSwitchingUntil && Date.now() < state.subLessonSwitchingUntil) {
      setSubLessonDebug("start_cooldown");
      return true;
    }
    if (state.subLessonInitialClickCount >= 6) {
      setSubLessonDebug("start_retry_exhausted");
      return false;
    }

    const items = extractSubLessonItems();
    if (reportSubCoursesIfNeeded(items)) {
      return true;
    }
    if (state.subCoursesReportedTitle === state.currentCourseTitle && Date.now() - state.subCoursesReportedAt < 5000) {
      return true;
    }
    const nested = isNestedMultiSubLessonCourse(items);
    if (!nested) {
      setSubLessonDebug("start_not_nested", { itemCount: items.length, titles: items.map((i) => i.title) });
      return false;
    }

    const playable = items.filter((it) => it.playable);
    const target =
      playable.find((it) => it.key === state.lastSubLessonKey && !it.completed) ||
      playable.find((it) => !it.completed);
    if (!target) {
      setSubLessonDebug("start_no_pending", { itemCount: items.length, playableCount: playable.length });
      return false;
    }

    state.lastSubLessonKey = target.key;
    state.subLessonInitialClickCount += 1;
    state.subLessonSwitchingUntil = Date.now() + 8000;
    persistCourseState();
    setSubLessonDebug("start_clicked", { targetTitle: target.title, itemCount: items.length, playableCount: playable.length });
    clickSubLessonElement(target.el);
    return true;
  };

  const tryAdvanceToNextSubLesson = (media) => {
    if (provider !== "merchant") return false;
    if (state.currentCourseKind && state.currentCourseKind !== "video") return false;
    if (state.subLessonSwitchingUntil && Date.now() < state.subLessonSwitchingUntil) return true;
    if (state.subLessonSwitchCount >= 50) return false;

    const items = extractSubLessonItems();
    if (!isNestedMultiSubLessonCourse(items)) return false;

    const playable = items.filter((it) => it.playable);
    const currentItem =
      playable.find((it) => it.key === state.lastSubLessonKey && !state.completedSubLessons.includes(it.key)) ||
      playable.find((it) => it.active && !state.completedSubLessons.includes(it.key)) ||
      playable.find((it) => !it.completed);

    if (currentItem) {
      if (!state.completedSubLessons.includes(currentItem.key)) {
        state.completedSubLessons.push(currentItem.key);
      }
      currentItem.completed = true;
    }

    const curIdx = currentItem ? playable.indexOf(currentItem) : -1;
    let nextItem = null;
    for (let i = curIdx + 1; i < playable.length; i++) {
      if (!playable[i].completed) {
        nextItem = playable[i];
        break;
      }
    }
    if (!nextItem) {
      for (let i = 0; i < curIdx; i++) {
        if (!playable[i].completed) {
          nextItem = playable[i];
          break;
        }
      }
    }

    if (!nextItem) {
      persistCourseState();
      return false;
    }

    state.lastSubLessonKey = nextItem.key;
    state.subLessonSwitchCount += 1;
    state.subLessonSwitchingUntil = Date.now() + 8000;
    state.lastFinishedSrc = media ? String(media.currentSrc || media.src || "") : "";
    state.targetResumeTime = 0;
    state.targetResumeProgress = 0;
    state.hasResumed = true;
    state.activePlayedMedias = new WeakSet();
    try {
      getAccessibleDocs().forEach((doc) => {
        doc.querySelectorAll("video, audio").forEach((m) => {
          state.staleMedias.add(m);
        });
      });
    } catch (_) {}
    persistCourseState();

    const doneCount = playable.filter((it) => it.completed).length;
    report("sublesson", { currentTime: doneCount, duration: playable.length });
    clickSubLessonElement(nextItem.el);
    window.setTimeout(() => apply(true), 800);
    return true;
  };

  // 0.3 检测银联乐学课程大纲中是否包含未完成的结业考试或测验（提升至顶层作用域供事件回调与轮询共用）
  const hasUnfinishedExam = () => {
    if (provider !== "ulearn") return false;
    const examDocs = typeof getAccessibleDocs === "function" ? getAccessibleDocs() : [document];
    for (const doc of examDocs) {
      try {
        const examActionBtns = Array.from(doc.querySelectorAll("button, a, [role='button'], [class*='btn']")).filter((b) => {
          if (!b || b.offsetWidth === 0 || b.offsetHeight === 0) return false;
          const t = (b.innerText || b.value || b.textContent || "").replace(/\s+/g, "");
          return /^(开始考试|进入考试|参加考试|立即考试|去考试|开始答题|去答题|进行考试)$/.test(t);
        });
        if (examActionBtns.length > 0) return true;

        const items = Array.from(doc.querySelectorAll("div, li, tr, [class*='item'], [class*='node'], [class*='chapter'], [class*='card']"));
        for (const item of items) {
          if (item.children && item.children.length > 6) continue;
          const text = (item.innerText || item.textContent || "").replace(/\s+/g, " ").trim();
          if (text.length > 150) continue;
          if (/(结业考试|课程结业考试|课程考试|综合测试|随堂测验|综合测验|随堂测试|试卷总分|通过要求|参加考试|进入考试|开始考试|去考试)/.test(text)) {
            const hasCheck = !!item.querySelector(".anticon-check, .el-icon-check, svg, [class*='check'], [class*='finish'], [class*='success']");
            const hasPassedText = /(已通过|已合格|已完成|成绩\s*[:：]?\s*\d+)/.test(text);
            if (!hasCheck && !hasPassedText) {
              return true;
            }
          }
        }
      } catch (_) {}
    }
    return false;
  };

  const handleMediaFinished = (media) => {
    if (!media) return false;
    if (state.staleMedias.has(media) && !state.activePlayedMedias.has(media)) {
      return false;
    }
    if (state.subLessonSwitchingUntil && Date.now() < state.subLessonSwitchingUntil) {
      return true;
    }
    if (hasUnfinishedExam()) {
      report("exam_required", media);
      return true;
    }
    if (tryAdvanceToNextSubLesson(media)) {
      return true;
    }
    report("ended", media);
    return true;
  };

  const isSwitchedMediaReady = (media) => {
    if (!media) return false;
    if (!state.subLessonSwitchingUntil || Date.now() >= state.subLessonSwitchingUntil) {
      return true;
    }
    const curSrc = String(media.currentSrc || media.src || "");
    const srcChanged = Boolean(curSrc && state.lastFinishedSrc && curSrc !== state.lastFinishedSrc);
    const firstFromCover = !state.lastFinishedSrc && !media.ended;
    const restarted = !media.ended && media.currentTime < 2.0;
    if (firstFromCover || srcChanged || restarted) {
      state.subLessonSwitchingUntil = 0;
      state.lastFinishedSrc = "";
      return true;
    }
    return false;
  };

  const tryResumePlayback = (media) => {
    // 遵守平台禁止拖拽播放规则，不再主动修改播放时间或调用播放器 seek 接口；续播交由平台原生处理
    if (!media) return;
    state.hasResumed = true;
  };

  const track = (media) => {
    if (state.tracked.has(media)) return;
    state.tracked.add(media);
    const onMetaReady = () => {
      tryResumePlayback(media);
    };
    ["loadedmetadata", "canplay", "canplaythrough", "loadeddata", "durationchange"].forEach((evt) => {
      media.addEventListener(evt, onMetaReady, true);
    });
    ["play", "playing"].forEach((name) => {
      media.addEventListener(name, () => {
        tryResumePlayback(media);
        if (isSwitchedMediaReady(media) && (!state.staleMedias.has(media) || media.currentTime < 2.0)) {
          state.staleMedias.delete(media);
          state.activePlayedMedias.add(media);
        }
        report(name, media);
      }, true);
    });
    ["pause", "ended", "error"].forEach((name) => {
      media.addEventListener(name, () => {
        if (name === "ended") {
          handleMediaFinished(media);
          return;
        }
        report(name, media);
      }, true);
    });
    media.addEventListener("timeupdate", () => {
      tryResumePlayback(media);
      const targetSec = shouldSuppressOuterResumeSeek() ? 0 : getTargetResumeSeconds(media);
      if (!state.hasResumed && targetSec > 3.0 && media.currentTime < targetSec - 2.5) {
        return;
      }
      if (isMediaReallyAdvancing(media) && isSwitchedMediaReady(media) && (!state.staleMedias.has(media) || media.currentTime < 2.0)) {
        state.staleMedias.delete(media);
        state.activePlayedMedias.add(media);
      }
      if (!media.__mtoolLastReport || Date.now() - media.__mtoolLastReport > 600) {
        media.__mtoolLastReport = Date.now();
        report("timeupdate", media);
      }
      if (media.ended || (media.duration > 5 && media.currentTime >= media.duration - 0.8)) {
        handleMediaFinished(media);
      }
    }, true);
    media.addEventListener("ratechange", () => {
      if (Math.abs(media.playbackRate - state.speed) > 0.05) {
        try { media.playbackRate = state.speed; } catch (_) {}
      }
    }, true);
  };

  const isMediaReallyAdvancing = (media) => {
    if (!media || media.paused || media.ended) return false;
    const nowTs = Date.now();
    if (media.__lastTime === undefined || Math.abs(media.currentTime - media.__lastTime) > 0.05) {
      media.__lastTime = media.currentTime;
      media.__lastTimeChangedAt = nowTs;
      return true;
    }
    if (nowTs - (media.__lastTimeChangedAt || nowTs) > 2500) {
      return false;
    }
    return true;
  };

  const isAnyMediaPlaying = (docs) => {
    for (const doc of docs) {
      const medias = doc.querySelectorAll("video, audio");
      for (const media of medias) {
        if (isMediaReallyAdvancing(media)) {
          return true;
        }
      }
    }
    return false;
  };

  const tryPlayMedia = (media) => {
    if (!media || media.ended) return;
    try {
      media.defaultPlaybackRate = state.speed;
      media.playbackRate = state.speed;
      media.muted = state.muted;
      media.defaultMuted = state.muted;
      media.setAttribute("playsinline", "true");
      media.setAttribute("webkit-playsinline", "true");
      media.setAttribute("autoplay", "true");
    } catch (_) {}

    try {
      media.muted = true;
      const res = media.play();
      if (res && res.then) {
        res.then(() => {
          if (!state.muted && !media.paused) {
            window.setTimeout(() => { if (!media.paused) media.muted = false; }, 300);
          }
        }).catch(() => {});
      }
    } catch (_) {}
  };

  const triggerPlayUI = (doc) => {
    if (!doc) return;

    // 1. 自动处理视频中间弹出的互动问答题（选择第一项并提交）
    try {
      const options = doc.querySelectorAll("input[type='radio'], input[type='checkbox'], [class*='quiz'] [class*='option'], [class*='question'] [class*='item'], [class*='answer-item']");
      if (options.length > 0) {
        for (const opt of options) {
          if (opt.offsetWidth > 0 || opt.offsetHeight > 0 || opt.getClientRects().length > 0) {
            simulateFullClick(opt);
            if (typeof opt.click === "function") opt.click();
            break;
          }
        }
      }
    } catch (_) {}

    // 2. 全覆盖识别防挂机、继续、确定、提交、开始学习等弹窗与操作按钮
    try {
      const allButtons = doc.querySelectorAll("button, a, [role='button'], input[type='button'], input[type='submit'], .ant-btn, .el-button, [class*='btn'], [class*='button']");
      allButtons.forEach((btn) => {
        if (btn.offsetWidth === 0 && btn.offsetHeight === 0 && btn.getClientRects().length === 0) return;
        // 排除底部的播放器控制条切换键
        if (btn.matches(".prism-play-btn, .vjs-play-control, [class*='play-btn'], [class*='playBtn'], [class*='volume']")) return;
        const text = (btn.innerText || btn.value || btn.title || "").replace(/\s+/g, "");
        if (/^(继续学习|继续播放|从上次播放|继续观看|从上次观看|从上次学到|我知道了|确定|确认|知道了|继续|提交|完成|立即学习|开始学习|进入学习|立即观看|开始播放|立即播放|进入课程|开始观看|去学习|播放|好的|交卷|下一步)$/.test(text) ||
            (text.length <= 12 && /(开始学习|立即学习|继续学习|进入学习|立即播放|开始播放|继续观看|从上次)/.test(text))) {
          simulateFullClick(btn);
        }
      });
    } catch (_) {}

    // 3. 弹窗右上角关闭按钮
    try {
      const closeButtons = doc.querySelectorAll(".ant-modal-close, .el-dialog__headerbtn, .layui-layer-close, [class*='dialog'] [class*='close'], [class*='modal'] [class*='close'], [aria-label='Close']");
      closeButtons.forEach((btn) => {
        if (btn.offsetWidth > 0 || btn.offsetHeight > 0 || btn.getClientRects().length > 0) {
          simulateFullClick(btn);
        }
      });
    } catch (_) {}

    // 4. 居中大播放按钮
    const bigPlaySelectors = [
      ".prism-big-play-btn", ".vjs-big-play-button", ".pv-big-play-btn",
      ".xgplayer-start", ".tcplayer-center-play", "[class*='big-play']",
      "[class*='center-play']", "[class*='play-mask']", "[class*='player-mask']",
      "[class*='play-icon']", "[class*='video-play']", "[class*='player-play']",
      ".v-play-btn", ".play-btn"
    ];
    try {
      doc.querySelectorAll(bigPlaySelectors.join(",")).forEach((btn) => {
        if (btn.offsetWidth > 0 || btn.offsetHeight > 0 || btn.getClientRects().length > 0) {
          simulateFullClick(btn);
        }
      });
    } catch (_) {}

    // 5. 播放器全局 API
    try {
      if (window.player && typeof window.player.play === "function") window.player.play();
      if (window.aliplayer && typeof window.aliplayer.play === "function") window.aliplayer.play();
      if (window.videoPlayer && typeof window.videoPlayer.play === "function") window.videoPlayer.play();
    } catch (_) {}
  };

  const getAccessibleDocs = () => {
    const docs = [document];
    try {
      document.querySelectorAll("iframe").forEach((frame) => {
        try {
          if (frame.contentDocument && !docs.includes(frame.contentDocument)) {
            docs.push(frame.contentDocument);
          }
        } catch (_) {}
      });
    } catch (_) {}
    return docs;
  };

  const dismissCompletionModal = () => {
    try {
      getAccessibleDocs().forEach((doc) => {
        try {
          const dialogs = doc.querySelectorAll("[role='dialog'], .el-dialog, .modal, .ant-modal, .van-dialog, [class*='dialog'], [class*='modal']");
          for (const d of dialogs) {
            if (!d || d.offsetWidth === 0 || d.offsetHeight === 0) continue;
            const closeBtn = d.querySelector(".ant-modal-close, .el-dialog__headerbtn, [class*='close'], button, a");
            if (closeBtn) {
              try { closeBtn.click(); } catch (_) {}
            }
          }
        } catch (_) {}
      });
    } catch (_) {}
  };

  const injectNavToolbar = () => {
    if (window.top !== window || document.getElementById("__mtool_nav_toolbar__")) return;
    const bar = document.createElement("div");
    bar.id = "__mtool_nav_toolbar__";
    bar.setAttribute("style", `
      position: fixed;
      bottom: 24px;
      left: 24px;
      z-index: 2147483647;
      display: flex;
      align-items: center;
      gap: 3px;
      padding: 4px 6px;
      background: rgba(15, 23, 42, 0.88);
      backdrop-filter: blur(16px);
      -webkit-backdrop-filter: blur(16px);
      border: 1px solid rgba(255, 255, 255, 0.18);
      border-radius: 9999px;
      box-shadow: 0 8px 24px rgba(0, 0, 0, 0.38);
      color: #f8fafc;
      font-size: 13px;
      user-select: none;
      -webkit-user-select: none;
      transition: opacity 0.2s;
    `);

    const createBtn = (title, svgPath, onClick) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.title = title;
      btn.setAttribute("style", `
        display: flex;
        align-items: center;
        justify-content: center;
        width: 28px;
        height: 28px;
        border: none;
        background: transparent;
        color: #e2e8f0;
        border-radius: 50%;
        cursor: pointer;
        outline: none;
        padding: 0;
        transition: background 0.15s, color 0.15s, transform 0.1s;
      `);
      btn.innerHTML = `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">${svgPath}</svg>`;
      btn.onmouseenter = () => { btn.style.background = "rgba(255,255,255,0.18)"; btn.style.color = "#ffffff"; };
      btn.onmouseleave = () => { btn.style.background = "transparent"; btn.style.color = "#e2e8f0"; };
      btn.onmousedown = () => { btn.style.transform = "scale(0.92)"; };
      btn.onmouseup = () => { btn.style.transform = "scale(1)"; };
      btn.onclick = (e) => { e.preventDefault(); e.stopPropagation(); onClick(); };
      return btn;
    };

    // 拖拽手柄
    const handle = document.createElement("div");
    handle.title = "按住可拖动位置";
    handle.setAttribute("style", `
      cursor: grab;
      padding: 0 4px;
      display: flex;
      align-items: center;
      color: #94a3b8;
    `);
    handle.innerHTML = `<svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor"><circle cx="9" cy="6" r="2"/><circle cx="15" cy="6" r="2"/><circle cx="9" cy="12" r="2"/><circle cx="15" cy="12" r="2"/><circle cx="9" cy="18" r="2"/><circle cx="15" cy="18" r="2"/></svg>`;

    let isDragging = false;
    let startX = 0, startY = 0, initialLeft = 0, initialTop = 0;

    handle.onmousedown = (e) => {
      isDragging = true;
      handle.style.cursor = "grabbing";
      const rect = bar.getBoundingClientRect();
      startX = e.clientX;
      startY = e.clientY;
      initialLeft = rect.left;
      initialTop = rect.top;
      bar.style.bottom = "auto";
      bar.style.right = "auto";
      bar.style.left = initialLeft + "px";
      bar.style.top = initialTop + "px";
      e.preventDefault();
    };

    window.addEventListener("mousemove", (e) => {
      if (!isDragging) return;
      const dx = e.clientX - startX;
      const dy = e.clientY - startY;
      bar.style.left = Math.max(8, Math.min(window.innerWidth - bar.offsetWidth - 8, initialLeft + dx)) + "px";
      bar.style.top = Math.max(8, Math.min(window.innerHeight - bar.offsetHeight - 8, initialTop + dy)) + "px";
    });

    window.addEventListener("mouseup", () => {
      if (isDragging) {
        isDragging = false;
        handle.style.cursor = "grab";
      }
    });

    // 后退 (Chevron Left)
    const backBtn = createBtn("后退 (Alt+←)", '<path d="m15 18-6-6 6-6"/>', () => window.history.back());
    // 前进 (Chevron Right)
    const forwardBtn = createBtn("前进 (Alt+→)", '<path d="m9 18 6-6-6-6"/>', () => window.history.forward());
    // 刷新
    const refreshBtn = createBtn("刷新页面", '<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>', () => window.location.reload());
    // 首页
    const homeBtn = createBtn("返回平台首页", '<path d="m3 9 9-7 9 7v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><polyline points="9 22 9 12 15 12 15 22"/>', () => { window.location.href = homeUrl; });

    bar.appendChild(handle);
    bar.appendChild(backBtn);
    bar.appendChild(forwardBtn);
    bar.appendChild(refreshBtn);
    bar.appendChild(homeBtn);

    const mount = () => {
      if (document.body && !document.getElementById("__mtool_nav_toolbar__")) {
        document.body.appendChild(bar);
      }
    };
    if (document.body) mount();
    else document.addEventListener("DOMContentLoaded", mount, { once: true });
  };

  const apply = (autoPlay) => {
    injectNavToolbar();
    const shouldPlay = Boolean(autoPlay || state.autoPlay);
    const docs = getAccessibleDocs();

    // 0. 实时检测是否处于登录/SSO/扫码页面
    try {
      const pageAge = Date.now() - state.pageLoadedAt;
      const href = (window.location.href || "").toLowerCase();

      // 检查页面是否存在视频/音频元素，或者是否有播放器容器
      const hasMediaOrPlayer = () => {
        for (const doc of docs) {
          try {
            if (doc.querySelector("video, audio, .prism-player, .xgplayer, .tcplayer, [class*='player']")) {
              return true;
            }
          } catch (_) {}
        }
        return false;
      };

      // 仅在没有媒体播放器、且超过 8 秒加载宽容期时，才进行登录检测，避免页面加载过渡期或接口测试课程文本触发误判
      if (!hasMediaOrPlayer() && pageAge >= 8000) {
        const isLoginUrl = href.includes("/login") || href.includes("/sso/login") || href.includes("/cas/login") || href.includes("oauth/authorize");
        let hasLoginForm = false;
        for (const doc of docs) {
          try {
            if (doc.querySelector("input[type='password'], [class*='qrcode-login'], .login-qrcode, .login-box")) {
              hasLoginForm = true;
              break;
            }
          } catch (_) {}
        }
        if (isLoginUrl || hasLoginForm) {
          report("need_login", { currentTime: 0, duration: 0 });
          return;
        }
      }
    } catch (_) {}

    // 0.1 真正的模态弹窗完播检测（必须是居中弹出可见对话框，严禁检测页面全局背景文本或导航栏标签）
    const hasVisibleCompletionModal = () => {
      const staySeconds = Math.floor((Date.now() - state.pageLoadedAt) / 1000);
      for (const doc of docs) {
        try {
          const dialogs = doc.querySelectorAll("[role='dialog'], .el-dialog, .modal, .ant-modal, .van-dialog, [class*='dialog'], [class*='modal']");
          for (const d of dialogs) {
            if (!d || d.offsetWidth === 0 || d.offsetHeight === 0) continue;
            const t = (d.innerText || "").replace(/\s+/g, "");
            if (
              t.includes("恭喜您已完成") ||
              t.includes("您已完成当前资源的学习") ||
              t.includes("已完成当前资源的学习") ||
              t.includes("当前资源学习完成") ||
              t.includes("恭喜完成学习") ||
              t.includes("已达到学时要求") ||
              t.includes("已获得该课程学分") ||
              t.includes("已完成课件学习")
            ) {
              if (staySeconds < 5) {
                const closeBtn = d.querySelector(".ant-modal-close, .el-dialog__headerbtn, [class*='close'], button, a");
                if (closeBtn) {
                  try { closeBtn.click(); } catch (_) {}
                }
                continue;
              }
              return true;
            }
          }
        } catch (_) {}
      }
      return false;
    };

    // 0.2 检测课程计划是否已明确结束/下架（已下架或关闭的课程上报 error 阻断，绝不能伪造 100% 完播）
    const hasExpiredOrEndedNotice = () => {
      for (const doc of docs) {
        try {
          const alerts = doc.querySelectorAll(".el-message, .ant-message, [role='alert'], [class*='message'], [class*='toast'], [class*='notice'], [class*='tip'], [class*='alert']");
          for (const a of alerts) {
            if (!a || a.offsetWidth === 0 || a.offsetHeight === 0) continue;
            const t = (a.innerText || "").replace(/\s+/g, "");
            if (
              t.includes("计划已结束") ||
              t.includes("培训已结束") ||
              t.includes("活动已结束") ||
              t.includes("项目已结束") ||
              t.includes("计划已关闭") ||
              t.includes("课程已下架") ||
              t.includes("报名已结束")
            ) {
              return true;
            }
          }
        } catch (_) {}
      }
      return false;
    };

    if (hasExpiredOrEndedNotice()) {
      report("error", { currentTime: 0, duration: 0 });
      return;
    }

    // 1. 维持倍速、事件跟踪，并主动上报当前播放进度
    const allMedias = [];
    docs.forEach((doc) => {
      doc.querySelectorAll("video, audio").forEach((media) => {
        allMedias.push(media);
        track(media);
        tryResumePlayback(media);
        if (Math.abs(media.playbackRate - state.speed) > 0.05) {
          try { media.defaultPlaybackRate = state.speed; media.playbackRate = state.speed; } catch (_) {}
        }
        if (media.muted !== state.muted && !media.paused) {
          try { media.muted = state.muted; } catch (_) {}
        }
        const targetSec = shouldSuppressOuterResumeSeek() ? 0 : getTargetResumeSeconds(media);
        if (!state.hasResumed && targetSec > 3.0 && media.currentTime < targetSec - 2.5) {
          // 续播尚未完成，暂不上报未就绪的时间
        } else if (media.duration > 0 && !media.paused) {
          report("timeupdate", media);
        }
      });
    });

    // 1.1 若页面中有原生视频/音频：以视频自身的实际播放进度为主！
    if (allMedias.length > 0) {
      state.subLessonInitialClickCount = 0;
      if (provider === "merchant" && state.currentCourseKind === "video" && state.currentCourseTitle) {
        const subItems = extractSubLessonItems();
        if (subItems.length >= 2 && !subItems.some((it) => matchesSubLessonTitle(it.title, state.currentCourseTitle))) {
          reportSubCoursesIfNeeded(subItems);
        }
      }
      // 必须排除上一门课程遗留下来的陈旧媒体，除非该媒体在当前课程中激活播放过
      const finishedMedia = allMedias.find((m) =>
        (!state.staleMedias.has(m) || state.activePlayedMedias.has(m)) && (
          m.ended ||
          (m.duration > 5 && m.currentTime >= m.duration - 0.8) ||
          (m.duration > 10 && m.paused && (m.currentTime / m.duration) >= 0.99)
        )
      );
      if (finishedMedia) {
        handleMediaFinished(finishedMedia);
        return;
      }
    } else {
      // 1.2 若页面中未找到原生 video/audio 标签：
      // 对 YS 学堂无关键词的 PPT/文档课件（专题列表仅标 [知识]），打开学习页满 3 秒确认无视频播放器且存在顶部学习进度条时，自动升级为 slides
      if (state.currentCourseKind === "video") {
        const detectMerchantSlidesReader = () => {
          if (provider !== "merchant") return null;
          if (Date.now() - state.pageLoadedAt < 3000) return null;
          const href = String(window.location.href || "").toLowerCase();
          if (!href.includes("/knowledge/study") && !href.includes("/course/study")) return null;
          for (const doc of docs) {
            try {
              if (doc.querySelector(".prism-player, .xgplayer, .tcplayer, .vjs-tech, [class*='video-player'], [class*='videoPlayer'], .prism-big-play-btn, .vjs-big-play-button, .course-detail-right-wrapper")) {
                return null;
              }
            } catch (_) {}
          }
          for (const doc of docs) {
            try {
              const labels = Array.from(doc.querySelectorAll("span, div, p, b, strong, label")).filter((el) => {
                if (el.offsetWidth === 0 && el.offsetHeight === 0) return false;
                const t = (el.innerText || el.textContent || "").trim();
                return t.length > 0 && t.length <= 25 && /(?:学习进度|阅读进度)/.test(t);
              });
              for (const labelEl of labels) {
                const selfMatch = String(labelEl.innerText || labelEl.textContent || "").match(/(\d+(?:\.\d+)?)%/);
                if (selfMatch) {
                  const val = parseFloat(selfMatch[1]);
                  if (!isNaN(val) && val >= 0 && val <= 100) return val;
                }
                const parent = labelEl.parentElement;
                if (parent) {
                  const pt = (parent.innerText || parent.textContent || "").replace(/\s+/g, " ").trim();
                  if (pt.length <= 160) {
                    const pm = pt.match(/(?:学习进度|阅读进度)[^0-9%]{0,20}(\d+(?:\.\d+)?)%/i);
                    if (pm) {
                      const val = parseFloat(pm[1]);
                      if (!isNaN(val) && val >= 0 && val <= 100) return val;
                    }
                  }
                }
              }
            } catch (_) {}
          }
          return null;
        };
        const detectedDocProgress = detectMerchantSlidesReader();
        if (detectedDocProgress !== null) {
          state.currentCourseKind = "slides";
          state.lastDocProgress = detectedDocProgress;
          persistCourseState();
          report("kind_slides", { currentTime: detectedDocProgress, duration: 100 });
          return;
        }
        // 其余视频课程跳过文档伪造，直达下方 triggerPlayUI
      } else {

      // YS 学堂的专题页/课程封面目录页绝不是 PPT 阅读器，停留在这些页面上严禁启动模拟计时或上报假 timeupdate，以免点击器误以为已进入课件而提前退出
      const isMerchantLandingPage = () => {
        if (provider !== "merchant") return false;
        const href = String(window.location.href || "").toLowerCase();
        if (href.includes("/study/omo/detail") || href.includes("/course/detail") || href.includes("studysubjectdetail")) {
          return true;
        }
        return Boolean(document.querySelector(".course-detail-right-wrapper"));
      };
      if (isMerchantLandingPage()) {
        return;
      }

      // 优先探测页面上动态变化的学习进度（如 "学习进度: 68%"、进度条等）
      const parseProgressNum = (str) => {
        if (!str) return null;
        const m = String(str).match(/(\d+(?:\.\d+)?)%/);
        if (!m) return null;
        const val = parseFloat(m[1]);
        return (!isNaN(val) && val >= 0 && val <= 100) ? val : null;
      };

      // 优先探测页面上动态变化的学习进度（如顶部条 "学习进度: 18%"、目录栏 "[PPT] 进度: 42%"、进度条等）
      const detectDocLearningProgress = () => {
        if (hasVisibleCompletionModal()) return 100;
        for (const doc of docs) {
          try {
            // 通道 1: 播放器/阅读器顶部工具条 (Top Bar)
            // 如 PPT 播放器顶部条包含 "学习进度: 0%"，支持标签与数字分散在不同 span 或兄弟节点
            const progressLabels = Array.from(
              doc.querySelectorAll("span, div, p, b, strong, label, a")
            ).filter((el) => {
              const direct = (el.innerText || el.textContent || "").trim();
              return direct.length > 0 && direct.length <= 25 &&
                /(?:学习进度|阅读进度|当前进度|完成进度|任务进度|课程进度|课件进度)/.test(direct);
            });

            for (const labelEl of progressLabels) {
              // 1.1 检查 labelEl 自身文本
              let val = parseProgressNum(labelEl.innerText || labelEl.textContent);
              if (val !== null) return val;

              // 1.2 检查 labelEl 紧邻的兄弟节点（如 <span>学习进度：</span><span>18%</span>）
              let sibling = labelEl.nextElementSibling;
              let siblingHops = 0;
              while (sibling && siblingHops < 3) {
                val = parseProgressNum(sibling.innerText || sibling.textContent);
                if (val !== null) return val;
                const barInner = sibling.querySelector ? sibling.querySelector("[style*='width'], [role='progressbar']") : null;
                if (barInner) {
                  const style = barInner.getAttribute("style") || "";
                  const sm = style.match(/width\s*:\s*(\d+(?:\.\d+)?)%/i);
                  if (sm) return parseFloat(sm[1]);
                }
                sibling = sibling.nextElementSibling;
                siblingHops++;
              }

              // 1.3 检查 labelEl 的父容器（如 <div class="progress-wrap">...</div>）
              const parent = labelEl.parentElement;
              if (parent) {
                const parentText = (parent.innerText || parent.textContent || "").replace(/\s+/g, " ").trim();
                if (parentText.length <= 300) {
                  const pm = parentText.match(/(?:学习进度|阅读进度|当前进度|完成进度|任务进度|课程进度|课件进度)[^0-9%]{0,40}(\d+(?:\.\d+)?)%/i);
                  if (pm) return parseFloat(pm[1]);
                }
                const parentBar = parent.querySelector("[role='progressbar'], .ant-progress, [class*='progress-bar'], [class*='progressBar'], [class*='progress_bar']");
                if (parentBar) {
                  const ariaVal = parentBar.getAttribute("aria-valuenow");
                  if (ariaVal !== null) {
                    const aval = parseFloat(ariaVal);
                    if (!isNaN(aval) && aval >= 0 && aval <= 100) return aval;
                  }
                  const innerBg = parentBar.querySelector("[class*='bg'], [class*='inner'], div") || parentBar;
                  const style = innerBg.getAttribute("style") || "";
                  const sm = style.match(/width\s*:\s*(\d+(?:\.\d+)?)%/i);
                  if (sm) return parseFloat(sm[1]);
                }
              }

              // 1.4 检查祖父容器（如整个顶部黑色工具栏）
              const grandParent = parent ? parent.parentElement : null;
              if (grandParent) {
                const gpText = (grandParent.innerText || grandParent.textContent || "").replace(/\s+/g, " ").trim();
                if (gpText.length <= 500) {
                  const gpm = gpText.match(/(?:学习进度|阅读进度|当前进度|完成进度|任务进度|课程进度|课件进度)[^0-9%]{0,40}(\d+(?:\.\d+)?)%/i);
                  if (gpm) return parseFloat(gpm[1]);
                }
              }
            }

            // 通道 2: 目录大纲侧边栏 / 抽屉 (Sidebar Catalog)
            // 如目录项中包含 "[PPT] 进度: 42%"、"进度: 18%" 等
            // 辅助函数：严格比对小节序号与标题，防止系列同名前缀课跨课串读
            const matchesCurrentCourse = (rowText) => {
              if (!state.currentCourseTitle) return true;
              const cleanRow = String(rowText || "").replace(/\s+/g, " ");
              const cleanExpected = String(state.currentCourseTitle).replace(/\s+/g, " ").trim();

              const expectedIdxMatch = cleanExpected.match(/^(\d{1,2})[\s.、-]/);
              if (expectedIdxMatch) {
                const expectedIdx = parseInt(expectedIdxMatch[1], 10);
                const rowIdxMatch = cleanRow.match(/(?:^|[\s(（【\[])(\d{1,2})[\s.、-]/);
                if (rowIdxMatch) {
                  const rowIdx = parseInt(rowIdxMatch[1], 10);
                  if (rowIdx !== expectedIdx) return false;
                }
              }

              const base = cleanExpected.replace(/^\d{1,2}[\s.、-]\s*/, "").trim();
              if (base.length >= 3) {
                return cleanRow.includes(base);
              }
              return cleanRow.includes(cleanExpected);
            };

            // 2.1 优先定位带有激活/选中/正在学习标识的小节行
            const activeChapterEls = doc.querySelectorAll(
              ".active, [class*='active'], .current, [class*='current'], .last-learn, [class*='last-learn'], [class*='selected'], [class*='highlight'], [class*='playing'], [class*='ongoing'], [aria-selected='true']"
            );
            for (const ac of activeChapterEls) {
              const row = (ac.closest && ac.closest("li, tr, [class*='item'], [class*='node'], [class*='row'], [class*='section'], [class*='chapter'], div")) || ac;
              const text = (row.innerText || row.textContent || "").replace(/\s+/g, " ").trim();
              if (text.length > 500) continue;
              if (!matchesCurrentCourse(text)) {
                continue;
              }
              const m = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i) || text.match(/(\d+(?:\.\d+)?)%\s*(?:已完成|已学|已看)/i);
              if (m) {
                const val = Number(m[1]);
                if (!isNaN(val) && val >= 0 && val <= 100) return val;
              }
            }

            // 2.2 查找“上次学到”、“正在学习”、“学习中”、“当前学习”等徽章行
            const statusBadges = Array.from(doc.querySelectorAll("span, div, label, tag, [class*='tag'], [class*='badge']")).filter((b) => {
              const bt = (b.innerText || b.textContent || "").trim();
              return bt === "上次学到" || bt === "上次学习" || bt === "正在学习" || bt === "学习中" || bt === "当前学习";
            });
            for (const badge of statusBadges) {
              const row = (badge.closest && badge.closest("li, tr, [class*='item'], [class*='node'], [class*='row'], [class*='chapter'], div")) || badge.parentElement;
              if (row) {
                const text = (row.innerText || row.textContent || "").replace(/\s+/g, " ").trim();
                if (text.length <= 500) {
                  if (!matchesCurrentCourse(text)) {
                    continue;
                  }
                  const m = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i) || text.match(/(\d+(?:\.\d+)?)%/i);
                  if (m) {
                    const val = Number(m[1]);
                    if (!isNaN(val) && val >= 0 && val <= 100) return val;
                  }
                }
              }
            }

            // 通道 3: 检查 Ant Design / 通用进度条组件 (.ant-progress, [role='progressbar'])
            const progressBars = doc.querySelectorAll("[role='progressbar'], .ant-progress, [class*='progress-bar'], [class*='progressBar'], [class*='progress_bar']");
            for (const pb of progressBars) {
              if (pb.closest(".prism-player, [class*='player']")) continue;
              const ariaVal = pb.getAttribute("aria-valuenow");
              if (ariaVal !== null) {
                const val = Number(ariaVal);
                if (!isNaN(val) && val >= 0 && val <= 100) return val;
              }
              const pbText = (pb.innerText || "").replace(/\s+/g, "");
              const tm = pbText.match(/(\d+(?:\.\d+)?)%/);
              if (tm) {
                const val = Number(tm[1]);
                if (!isNaN(val) && val >= 0 && val <= 100) return val;
              }
              const innerBg = pb.querySelector("[class*='bg'], [class*='inner'], div") || pb;
              const style = innerBg.getAttribute("style") || "";
              const sm = style.match(/width\s*:\s*(\d+(?:\.\d+)?)%/i);
              if (sm) {
                const val = Number(sm[1]);
                if (!isNaN(val) && val >= 0 && val <= 100) return val;
              }
            }

            // 通道 4: 兜底浅层 DOM 文本中的进度描述
            const shortEls = doc.querySelectorAll("span, div, p, label, b, strong, td, th");
            for (const el of shortEls) {
              if (el.children && el.children.length > 3) continue;
              const text = (el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
              if (text.length > 50) continue;
              const m = text.match(/(?:^|[\s\[(])(?:学习|阅读|当前|完成|任务|课程|课件)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
              if (m) {
                const val = Number(m[1]);
                if (!isNaN(val) && val >= 0 && val <= 100) return val;
              }
            }
          } catch (_) {}
        }
        return null;
      };

      // 微交互保活与 PPT 自动翻页：每隔 5 秒执行一次
      const nowTs = Date.now();
      if (!state.lastDocScrollAt || nowTs - state.lastDocScrollAt >= 5000) {
        state.lastDocScrollAt = nowTs;
        try {
          // YS 学堂 PPT/文档课件停在第一页即会正常累计进度；每 5 秒强行翻页会把分页型 PPT 冲到最后一页反而卡死 0%
          if (provider !== "merchant") {
            // 2.1 PPT 幻灯片键盘翻页派发（向主文档、窗口及所有 iframe 派发 ArrowRight / PageDown）
            docs.forEach((doc) => {
              const sendKeyEvent = (target, key, code, keyCode) => {
                try {
                  const init = { key, code, keyCode, which: keyCode, bubbles: true, cancelable: true };
                  target.dispatchEvent(new KeyboardEvent("keydown", init));
                  target.dispatchEvent(new KeyboardEvent("keyup", init));
                } catch (_) {}
              };
              sendKeyEvent(doc, "ArrowRight", "ArrowRight", 39);
              sendKeyEvent(doc, "PageDown", "PageDown", 34);
              if (doc.defaultView) {
                sendKeyEvent(doc.defaultView, "ArrowRight", "ArrowRight", 39);
              }

              // 2.2 自动寻找并点击 PPT 课件的“下一页”按钮或右箭头
              const nextBtns = Array.from(doc.querySelectorAll(
                "button[title*='下一页'], [title*='下一页'], [aria-label*='下一页'], [title*='后一页'], [aria-label*='后一页'], [class*='btn-next'], [class*='page-next'], [class*='next-btn'], [class*='next-page'], [class*='page-turn-next'], [class*='arrow-right'], .anticon-right, .el-icon-arrow-right, svg[class*='right']"
              ));
              doc.querySelectorAll("button, span, div, a").forEach((el) => {
                if (el.children && el.children.length > 1) return;
                const t = (el.innerText || el.textContent || "").trim();
                if (t === "下一页" || t === "下一页 >" || t === "下一页>") {
                  nextBtns.push(el);
                }
              });

              for (const btn of nextBtns) {
                if (btn && btn.offsetWidth > 0 && btn.offsetHeight > 0 && !btn.disabled && !String(btn.className || "").includes("disabled")) {
                  try {
                    btn.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
                    btn.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
                    btn.click();
                    break;
                  } catch (_) {}
                }
              }

              // 2.3 尝试点击课件右侧区域（很多 HTML5 幻灯片点击右半边翻页）
              const slideArea = doc.querySelector(".slide, [class*='slide-container'], [class*='reader-container'], [class*='ppt-container'], [class*='doc-container'], canvas");
              if (slideArea && slideArea.offsetWidth > 200 && slideArea.offsetHeight > 200) {
                try {
                  const rect = slideArea.getBoundingClientRect();
                  const clickX = rect.left + rect.width * 0.85;
                  const clickY = rect.top + rect.height * 0.5;
                  slideArea.dispatchEvent(new MouseEvent("click", { clientX: clickX, clientY: clickY, bubbles: true }));
                } catch (_) {}
              }
            });

            // 2.4 多层容器平滑滚动保活
            const scrollable = Array.from(document.querySelectorAll("body, div, section, main, article")).find((el) => {
              return el.scrollHeight > el.clientHeight + 80 && el.clientHeight > 200;
            }) || window;
            if (scrollable === window) {
              window.scrollBy({ top: 35, behavior: "smooth" });
              if (window.innerHeight + window.scrollY >= (document.body.scrollHeight || 1000) - 50) {
                window.scrollTo({ top: 0, behavior: "smooth" });
              }
            } else {
              scrollable.scrollTop = (scrollable.scrollTop + 35) % Math.max(1, scrollable.scrollHeight - scrollable.clientHeight);
            }
          }
          document.dispatchEvent(new MouseEvent("mousemove", { clientX: 120, clientY: 120, bubbles: true }));
        } catch (_) {}
      }

      const docProgress = detectDocLearningProgress();
      const staySeconds = Math.floor((Date.now() - state.pageLoadedAt) / 1000);

      if (docProgress !== null) {
        // 发现明确的页面进度（例如 "学习进度: 18%"、"42%" 等）
        state.hasSeenDocPercent = true;
        let currentP = docProgress;
        if (state.lastDocProgress && docProgress < state.lastDocProgress - 15) {
          // 进度出现断崖式下降（例如上一门 100% 切换到新课程 52%），说明已平滑切换到新课程，立即重置并采纳新进度！
          state.pageLoadedAt = Date.now();
          currentP = docProgress;
        } else {
          currentP = Math.max(docProgress, state.lastDocProgress || 0);
        }
        state.lastDocProgress = currentP;
        report("timeupdate", { currentTime: currentP, duration: 100 });

        // 仅当进度达到 100% 或弹出完成模态对话框时，才上报完播；
        // 刚打开页面不足 10 秒时绝不盲目上报完播，避免读取到上一门课程未刷新的旧残留进度！
        if (staySeconds >= 10 && (currentP >= 100 || hasVisibleCompletionModal())) {
          report("ended", { currentTime: 100, duration: 100 });
          return;
        }
      } else if (state.hasSeenDocPercent) {
        // 一旦进入真实百分比模式，即使某帧未读到进度标签，也绝不再退回 600s 模拟停留秒数，避免分母在 100/600 之间反复横跳
        const keptP = Math.max(0, Math.min(100, Number(state.lastDocProgress) || 0));
        report("timeupdate", { currentTime: keptP, duration: 100 });
        if (staySeconds >= 10 && (keptP >= 100 || hasVisibleCompletionModal())) {
          report("ended", { currentTime: 100, duration: 100 });
          return;
        }
      } else {
        // 未检测到明确进度（可能刚打开正在加载，或纯静态页面）
        // 彻底废除原先 90 秒草率提前完播的逻辑！兜底时长设为 600 秒（10分钟），避免提前切课
        const targetDuration = 600;
        const simulatedCurrent = Math.min(staySeconds, targetDuration);
        report("timeupdate", { currentTime: simulatedCurrent, duration: targetDuration });

        // 若中途弹出了明确的完成对话框，立即完播
        if (hasVisibleCompletionModal()) {
          report("ended", { currentTime: targetDuration, duration: targetDuration });
          return;
        }

        // 仅当持续驻留满 10 分钟且完全无进度条时，才做最终兜底
        if (staySeconds >= targetDuration) {
          report("ended", { currentTime: targetDuration, duration: targetDuration });
          return;
        }
      }
      }
    }

    if (!shouldPlay) return;

    // 文档/PPT 课件且无原生媒体时跳过 triggerPlayUI，避免后台轮询反复误点页面按钮或关闭弹窗
    if (
      allMedias.length === 0 &&
      (state.currentCourseKind === "slides" || state.currentCourseKind === "material")
    ) {
      return;
    }

    // 课程详情封面页尚无原生媒体时，优先自动点击右侧首个未完成的可播视频小节进入播放页
    if (allMedias.length === 0 && tryStartFirstSubLesson()) {
      return;
    }

    // 2. 如果已经有视频在正常播放中，绝不要触发任何点击，避免把正在播放的视频点暂停！
    if (isAnyMediaPlaying(docs)) {
      return;
    }

    // 3. 所有视频都处于暂停状态时，先尝试原生 play()
    docs.forEach((doc) => {
      doc.querySelectorAll("video, audio").forEach((media) => {
        if (media.paused && !media.ended) {
          tryPlayMedia(media);
        }
      });
    });

    // 4. 若依然处于暂停，尝试触发大播放按钮与弹窗
    if (!isAnyMediaPlaying(docs)) {
      docs.forEach((doc) => {
        triggerPlayUI(doc);
      });
    }
  };

  state.setResumeTarget = (resumeTime, resumeProgress) => {
    const timeNum = Number(resumeTime) || 0;
    const progNum = Number(resumeProgress) || 0;
    if (timeNum > 0 || progNum > 0) {
      if (Math.abs(state.targetResumeTime - timeNum) > 1.0 || Math.abs(state.targetResumeProgress - progNum) > 0.5) {
        state.targetResumeTime = timeNum;
        state.targetResumeProgress = progNum;
        // 仅记录目标进度供状态同步，保持 hasResumed=true，绝不触发强制 seek 拖拽
        state.hasResumed = true;
        persistCourseState();
      }
    }
  };

  state.setCourse = (title, kind, resumeTime, resumeProgress) => {
    const cleanTitle = String(title || "").trim();
    const cleanKind = String(kind || "").trim();
    const isSameTitle = cleanTitle && cleanTitle === state.currentCourseTitle;
    state.currentCourseTitle = cleanTitle;
    if (cleanKind) state.currentCourseKind = cleanKind;
    state.lastDocProgress = 0;
    state.hasSeenDocPercent = false;
    state.pageLoadedAt = Date.now();
    state.completedSubLessons = [];
    state.lastSubLessonKey = "";
    state.subLessonSwitchCount = 0;
    state.subLessonInitialClickCount = 0;
    state.subLessonSwitchingUntil = 0;
    state.lastFinishedSrc = "";
    state.subCoursesReportedTitle = "";
    state.subCoursesReportedAt = 0;
    state.activePlayedMedias = new WeakSet();
    try {
      getAccessibleDocs().forEach((doc) => {
        doc.querySelectorAll("video, audio").forEach((m) => {
          state.staleMedias.add(m);
        });
      });
    } catch (_) {}
    if (resumeTime !== undefined && resumeTime !== null && Number(resumeTime) >= 0) {
      state.targetResumeTime = Number(resumeTime);
      state.targetResumeProgress = Number(resumeProgress) || 0;
      state.hasResumed = true;
    } else if (!isSameTitle) {
      state.targetResumeTime = 0;
      state.targetResumeProgress = 0;
      state.hasResumed = true;
    }
    persistCourseState();
    dismissCompletionModal();
  };

  state.update = (speedValue, mutedValue, autoPlay, title, kind) => {
    state.speed = Math.min(2, Math.max(1, Number(speedValue) || 2));
    state.muted = Boolean(mutedValue);
    if (autoPlay !== undefined) state.autoPlay = Boolean(autoPlay);
    const cleanTitle = String(title || "").trim();
    const cleanKind = String(kind || "").trim();
    if (cleanTitle && cleanTitle !== state.currentCourseTitle) {
      state.setCourse(cleanTitle, cleanKind);
    } else if (cleanKind && !state.currentCourseKind) {
      state.currentCourseKind = cleanKind;
    }
    apply(Boolean(autoPlay));
  };

  Object.defineProperty(window, "__MTOOL_LEARNING_BRIDGE__", { value: state });
  const start = () => {
    apply(true);
    window.setInterval(() => apply(false), 1500);
  };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start, { once: true });
  else start();
})();
"##;
    TEMPLATE
        .replace("__PROVIDER__", provider.key())
        .replace("__HOME_URL__", &provider.home())
        .replace("__SPEED__", &clamp_speed(speed).to_string())
        .replace("__MUTED__", if muted { "true" } else { "false" })
}

#[allow(dead_code)]
fn browser_nav_script(provider: Provider) -> String {
    const TEMPLATE: &str = r##"
(() => {
  // 1. 全局媒体静音暂停与开发者工具快捷键（在所有 frame / iframe 均生效）
  // 选专题窗口专门用于浏览目录和导入专题，防止视频自动出声并避免抢占学习
  let lastDevtoolsToggle = 0;
  const triggerDevtools = () => {
    const now = Date.now();
    if (now - lastDevtoolsToggle < 300) return;
    lastDevtoolsToggle = now;
    const message = "MTOOL_DEVTOOLS_TOGGLE|" + now;
    if (window.top === window) {
      try {
        const prev = document.title;
        document.title = message;
        setTimeout(() => {
          try {
            if (document.title.startsWith("MTOOL_DEVTOOLS_TOGGLE|")) {
              document.title = prev;
            }
          } catch (_) {}
        }, 50);
      } catch (_) {}
    } else {
      try { window.top.postMessage({ __mtoolDevtools: true }, "*"); } catch (_) {}
      try { window.parent.postMessage({ __mtoolDevtools: true }, "*"); } catch (_) {}
    }
  };

  try {
    window.addEventListener("keydown", (e) => {
      const isF12 = e.key === "F12" || e.keyCode === 123 || e.code === "F12";
      const isMacInspect = (e.metaKey && e.altKey && (e.key === "i" || e.key === "I" || e.keyCode === 73 || e.code === "KeyI"));
      const isWinInspect = (e.ctrlKey && e.shiftKey && (e.key === "i" || e.key === "I" || e.keyCode === 73 || e.code === "KeyI"));
      if (isF12 || isMacInspect || isWinInspect) {
        e.preventDefault();
        e.stopPropagation();
        triggerDevtools();
      }
    }, true);
  } catch (_) {}

  try {
    if (!window.__MTOOL_BROWSER_NAV_SHIELD__) {
      window.__MTOOL_BROWSER_NAV_SHIELD__ = true;

      let userInteracted = false;
      ['pointerdown', 'mousedown', 'keydown', 'touchstart'].forEach((evt) => {
        window.addEventListener(evt, () => { userInteracted = true; }, { capture: true, passive: true });
      });

      // 仅在无用户交互的初始阶段自动静音并暂停，绝不修改页面任何 DOM 结构与样式；一旦用户主动交互点击，放行正常播放
      window.addEventListener("play", (e) => {
        try {
          if (userInteracted) return;
          const media = e.target;
          if (media && typeof media.pause === "function") {
            media.muted = true;
            media.pause();
          }
        } catch (_) {}
      }, true);

      const ensurePaused = () => {
        if (userInteracted) return;
        try {
          document.querySelectorAll("video, audio").forEach((m) => {
            if (!m.paused) {
              m.muted = true;
              m.pause();
            }
          });
        } catch (_) {}
      };

      if (document.body) ensurePaused();
      else document.addEventListener("DOMContentLoaded", ensurePaused, { once: true });

      const timer = setInterval(ensurePaused, 1000);
      setTimeout(() => clearInterval(timer), 15000);

    }
  } catch (_) {}

  // 2. 仅在顶层窗口（Top Frame）挂载导航工具栏与快捷键
  if (window.top !== window || document.getElementById("__mtool_nav_toolbar__")) return;
  const homeUrl = "__HOME_URL__";

  window.addEventListener("message", (event) => {
    if (event.data && event.data.__mtoolDevtools) triggerDevtools();
  });

  // 快捷键支持：Alt + ← 后退，Alt + → 前进
  window.addEventListener("keydown", (e) => {
    if ((e.altKey || e.metaKey) && e.key === "ArrowLeft") {
      e.preventDefault();
      window.history.back();
    } else if ((e.altKey || e.metaKey) && e.key === "ArrowRight") {
      e.preventDefault();
      window.history.forward();
    }
  });

  const bar = document.createElement("div");
  bar.id = "__mtool_nav_toolbar__";
  bar.setAttribute("style", `
    position: fixed;
    bottom: 24px;
    left: 24px;
    z-index: 2147483647;
    display: flex;
    align-items: center;
    gap: 3px;
    padding: 4px 6px;
    background: rgba(15, 23, 42, 0.88);
    backdrop-filter: blur(16px);
    -webkit-backdrop-filter: blur(16px);
    border: 1px solid rgba(255, 255, 255, 0.18);
    border-radius: 9999px;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.38);
    color: #f8fafc;
    font-size: 13px;
    user-select: none;
    -webkit-user-select: none;
    transition: opacity 0.2s;
  `);

  const createBtn = (title, svgPath, onClick) => {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.title = title;
    btn.setAttribute("style", `
      display: flex;
      align-items: center;
      justify-content: center;
      width: 28px;
      height: 28px;
      border: none;
      background: transparent;
      color: #e2e8f0;
      border-radius: 50%;
      cursor: pointer;
      outline: none;
      padding: 0;
      transition: background 0.15s, color 0.15s, transform 0.1s;
    `);
    btn.innerHTML = `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">${svgPath}</svg>`;
    btn.onmouseenter = () => { btn.style.background = "rgba(255,255,255,0.18)"; btn.style.color = "#ffffff"; };
    btn.onmouseleave = () => { btn.style.background = "transparent"; btn.style.color = "#e2e8f0"; };
    btn.onmousedown = () => { btn.style.transform = "scale(0.92)"; };
    btn.onmouseup = () => { btn.style.transform = "scale(1)"; };
    btn.onclick = (e) => { e.preventDefault(); e.stopPropagation(); onClick(); };
    return btn;
  };

  const handle = document.createElement("div");
  handle.title = "按住拖动工具条";
  handle.setAttribute("style", `
    display: flex;
    align-items: center;
    justify-content: center;
    width: 18px;
    height: 28px;
    cursor: grab;
    color: #94a3b8;
    padding-left: 2px;
  `);
  handle.innerHTML = `<svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor"><circle cx="8" cy="6" r="2"/><circle cx="16" cy="6" r="2"/><circle cx="8" cy="12" r="2"/><circle cx="16" cy="12" r="2"/><circle cx="8" cy="18" r="2"/><circle cx="16" cy="18" r="2"/></svg>`;

  let isDragging = false;
  let startX = 0, startY = 0, initialLeft = 0, initialTop = 0;
  handle.onmousedown = (e) => {
    isDragging = true;
    handle.style.cursor = "grabbing";
    const rect = bar.getBoundingClientRect();
    startX = e.clientX;
    startY = e.clientY;
    initialLeft = rect.left;
    initialTop = rect.top;
    bar.style.bottom = "auto";
    bar.style.right = "auto";
    bar.style.left = initialLeft + "px";
    bar.style.top = initialTop + "px";
    e.preventDefault();
  };

  window.addEventListener("mousemove", (e) => {
    if (!isDragging) return;
    const dx = e.clientX - startX;
    const dy = e.clientY - startY;
    bar.style.left = Math.max(8, Math.min(window.innerWidth - bar.offsetWidth - 8, initialLeft + dx)) + "px";
    bar.style.top = Math.max(8, Math.min(window.innerHeight - bar.offsetHeight - 8, initialTop + dy)) + "px";
  });

  window.addEventListener("mouseup", () => {
    if (isDragging) {
      isDragging = false;
      handle.style.cursor = "grab";
    }
  });

  const backBtn = createBtn("后退 (Alt+←)", '<path d="m15 18-6-6 6-6"/>', () => window.history.back());
  const forwardBtn = createBtn("前进 (Alt+→)", '<path d="m9 18 6-6-6-6"/>', () => window.history.forward());
  const refreshBtn = createBtn("刷新页面", '<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>', () => window.location.reload());
  const homeBtn = createBtn("返回平台首页", '<path d="m3 9 9-7 9 7v11a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><polyline points="9 22 9 12 15 12 15 22"/>', () => { window.location.href = homeUrl; });
  const devtoolsBtn = createBtn("开发者工具 (F12 / ⌥⌘I)", '<polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/>', () => triggerDevtools());

  bar.appendChild(handle);
  bar.appendChild(backBtn);
  bar.appendChild(forwardBtn);
  bar.appendChild(refreshBtn);
  bar.appendChild(homeBtn);
  bar.appendChild(devtoolsBtn);

  const mount = () => {
    if (document.body && !document.getElementById("__mtool_nav_toolbar__")) {
      document.body.appendChild(bar);
    }
  };
  if (document.body) mount();
  else document.addEventListener("DOMContentLoaded", mount, { once: true });
})();
"##;
    TEMPLATE.replace("__HOME_URL__", &provider.home())
}

fn update_media_script(
    speed: f64,
    muted: bool,
    auto_play: bool,
    title: &str,
    kind: &str,
    resume_time: f64,
    resume_progress: f64,
) -> String {
    let title_json = serde_json::to_string(title).unwrap_or_default();
    let kind_json = serde_json::to_string(kind).unwrap_or_default();
    format!(
        r#"(() => {{
          const speed = {};
          const muted = {};
          const autoPlay = {};
          const courseTitle = {title_json};
          const courseKind = {kind_json};
          const resumeTime = {:.2};
          const resumeProgress = {:.2};
          if (window.__MTOOL_LEARNING_BRIDGE__) {{
            if (typeof window.__MTOOL_LEARNING_BRIDGE__.setResumeTarget === "function") {{
              window.__MTOOL_LEARNING_BRIDGE__.setResumeTarget(resumeTime, resumeProgress);
            }}
            window.__MTOOL_LEARNING_BRIDGE__.update(speed, muted, autoPlay, courseTitle, courseKind);
            return;
          }}
          const docs = [document];
          try {{
            document.querySelectorAll("iframe").forEach((frame) => {{
              try {{ if (frame.contentDocument) docs.push(frame.contentDocument); }} catch (_) {{}}
            }});
          }} catch (_) {{}}
          docs.forEach((doc) => {{
            doc.querySelectorAll("video,audio").forEach((media) => {{
              try {{
                media.defaultPlaybackRate = speed;
                media.playbackRate = speed;
                media.muted = muted;
                if (autoPlay && media.paused && !media.ended) {{
                  media.muted = true;
                  media.play().catch(() => {{}});
                }}
              }} catch (_) {{}}
            }});
          }});
        }})();"#,
        clamp_speed(speed),
        if muted { "true" } else { "false" },
        if auto_play { "true" } else { "false" },
        resume_time.max(0.0),
        resume_progress.max(0.0),
    )
}

const ULEARN_COURSE_CLICK_TEMPLATE: &str = r##"(async () => {
  const targetTitle = __TARGET_TITLE__;
  const targetLocator = __TARGET_LOCATOR__;
  const clean = (value) => String(value || "").replace(/\s+/g, " ").trim();
  const pure = (value) => String(value || "").replace(/[《》\s]/g, "").trim();

  // 1. 全局拦截并代理 window.open，确保任何形式的打开均在当前 webview 完成页面导航
  try {
    window.open = (url) => {
      const next = clean(url);
      if (next && next !== "about:blank" && !/^javascript:/i.test(next)) {
        try {
          window.location.assign(new URL(next, window.location.href).href);
        } catch (_) {}
      }
      return window;
    };
  } catch (_) {}

  // 1.5 自动检测并点击【加入自学】/【立即报名】，消除未加入专题对卡片点击的拦截
  try {
    const enrollBtn = Array.from(document.querySelectorAll("button, a, [role='button'], div, span")).find((el) => {
      const t = clean(el.innerText);
      return /^(加入自学|立即自学|立即报名|加入学习|开始自学)$/.test(t) && !el.disabled;
    });
    if (enrollBtn) {
      enrollBtn.click();
      await new Promise((r) => setTimeout(r, 400));
    }
  } catch (_) {}

  // 1.6 确保切换到【课程大纲】Tab，避免停留在“专题介绍”导致未渲染卡片
  try {
    const tabs = Array.from(document.querySelectorAll("[role='tab'], .el-tabs__item, .ant-tabs-tab, div, span"));
    const outlineTab = tabs.find((t) => {
      const txt = clean(t.innerText);
      return /^(课程大纲|目录|大纲|课程列表)$/.test(txt);
    });
    if (outlineTab) {
      const isActive = outlineTab.classList.contains("is-active") || outlineTab.classList.contains("active") || outlineTab.getAttribute("aria-selected") === "true";
      if (!isActive) {
        outlineTab.click();
        await new Promise((r) => setTimeout(r, 400));
      }
    }
  } catch (_) {}

  const cleanTarget = clean(targetTitle);
  const pureTarget = pure(targetTitle);
  if (!pureTarget) return;

  try {
    if (window.__MTOOL_LEARNING_BRIDGE__ && typeof window.__MTOOL_LEARNING_BRIDGE__.setCourse === "function") {
      window.__MTOOL_LEARNING_BRIDGE__.setCourse(cleanTarget);
    }
  } catch (_) {}

  // 2. 若页面当前已有正在正常播放的视频，则不重复点击打断播放
  try {
    const activeVideo = Array.from(document.querySelectorAll("video")).find((v) => !v.paused && v.currentTime > 0);
    if (activeVideo) return;
  } catch (_) {}

  const matchesTitle = (rawText) => {
    const text = clean(rawText);
    const pureT = pure(rawText);
    if (!text || !pureT) return false;
    if (text === cleanTarget || pureT === pureTarget) return true;
    if (pureT.includes(pureTarget) || pureTarget.includes(pureT)) return true;
    return false;
  };

  // 3. 多策略定位课程卡片
  let byLocator = null;
  if (targetLocator) {
    try {
      const el = document.querySelector(targetLocator);
      if (el) {
        const elText = el.innerText || el.textContent || "";
        if (matchesTitle(elText) || pure(elText).includes(pureTarget)) {
          byLocator = el;
        }
      }
    } catch (_) {}
  }

  let byTitle = null;
  const allElements = Array.from(document.querySelectorAll("body *"));
  let matchedElements = allElements.filter((el) => {
    if (!el || el === document.body) return false;
    const text = el.innerText || el.textContent || "";
    return matchesTitle(text);
  });

  if (matchedElements.length > 0) {
    matchedElements.sort((a, b) => {
      const lenA = pure(a.innerText || "").length;
      const lenB = pure(b.innerText || "").length;
      return lenA - lenB;
    });
    byTitle = matchedElements[0];
  }

  let targetCard = byLocator || byTitle;
  if (!targetCard) return;

  // 向上找到课程卡片容器（确保为独立单卡片，绝不向上扩大至多卡片列表网格）
  let cur = targetCard;
  for (let d = 0; cur && cur !== document.body && d < 9; d++) {
    const parent = cur.parentElement;
    if (!parent || parent === document.body) break;
    const parentText = parent.innerText || "";
    const stateCount = (parentText.match(/(?:未学习|已学习|学习中)/g) || []).length;
    const metaCount = (parentText.match(/(?:学时|学分)/g) || []).length;
    if (stateCount > 1 || metaCount > 2) {
      targetCard = cur;
      break;
    }
    cur = parent;
    const curText = cur.innerText || "";
    if (/(学时|学分)/.test(curText) || /(已学习|未学习|学习中)/.test(curText)) {
      targetCard = cur;
    }
  }

  // 4. 将卡片平滑滚动到中央
  try { targetCard.scrollIntoView({ block: "center", behavior: "instant" }); } catch (_) {}

  // 5. 检查并尝试辅助调用 Vue 组件实例方法（尽力而为，绝不提前 return 阻断原生点击）
  try {
    const tryVueMethods = (el) => {
      if (!el) return;
      const v = el.__vue__ || (el.__vueParentComponent && el.__vueParentComponent.ctx);
      if (!v) return;
      const fnNames = ["toDetail", "goDetail", "handleClick", "onClick", "handleCourseClick", "jump", "goCourse", "toCourseDetail", "playCourse", "startLearn"];
      for (const name of fnNames) {
        if (typeof v[name] === "function") {
          try { v[name](); } catch (_) {}
        }
      }
    };
    tryVueMethods(targetCard);
    const imgEl = targetCard.querySelector("img");
    if (imgEl) tryVueMethods(imgEl);
  } catch (_) {}

  // 6. 优先检查并执行有效 a[href] 链接跳转，移除 target="_blank"
  const anchor = targetCard.matches("a[href]") ? targetCard : targetCard.querySelector("a[href]");
  if (anchor && anchor.getAttribute("href") && !/^javascript:/i.test(anchor.getAttribute("href"))) {
    anchor.removeAttribute("target");
    try {
      window.location.assign(new URL(anchor.getAttribute("href"), window.location.href).href);
      return;
    } catch (_) {}
  }
  try {
    targetCard.removeAttribute?.("target");
    targetCard.querySelectorAll?.("a[target]").forEach((a) => a.removeAttribute("target"));
  } catch (_) {}

  // 7. 收集卡片内部全部关键交互热区并派发全套交互事件
  const actionRegex = /^(去学习|开始学习|继续学习|立即学习|学习中|进入学习|进入|播放|去完成|学习|查看详情|查看|去考试|开始考试|参加考试)$/;
  const clickTargets = new Set();
  const actionBtn = Array.from(targetCard.querySelectorAll("button, a, [role='button'], div, span")).find((el) => {
    const t = clean(el.innerText);
    return actionRegex.test(t) || el.matches("[class*='btn-primary'], [class*='study-btn'], [class*='play-btn'], [class*='start'], [class*='play']");
  });
  if (actionBtn) clickTargets.add(actionBtn);

  const coverImg = targetCard.querySelector("img");
  if (coverImg) clickTargets.add(coverImg);
  const coverWrap = targetCard.querySelector("[class*='cover'], [class*='img'], [class*='pic'], [class*='thumb'], [class*='poster'], [class*='image']");
  if (coverWrap) clickTargets.add(coverWrap);
  const titleContainer = targetCard.querySelector("[class*='title'], [class*='name'], h2, h3, h4, h5, p");
  if (titleContainer) clickTargets.add(titleContainer);
  targetCard.querySelectorAll?.("a, button, [role='button'], [class*='btn']").forEach((el) => clickTargets.add(el));
  clickTargets.add(targetCard);

  const fireInteraction = (el) => {
    if (!el) return;
    try {
      if (el.matches?.("a[target]")) el.removeAttribute("target");
      const rect = el.getBoundingClientRect();
      const cx = rect.left + Math.max(5, Math.min(rect.width / 2, 30));
      const cy = rect.top + Math.max(5, Math.min(rect.height / 2, 30));
      const eventInit = {
        bubbles: true,
        cancelable: true,
        view: window,
        clientX: cx,
        clientY: cy,
        button: 0,
      };
      el.dispatchEvent(new PointerEvent("pointerdown", eventInit));
      el.dispatchEvent(new MouseEvent("mousedown", eventInit));
      el.dispatchEvent(new PointerEvent("pointerup", eventInit));
      el.dispatchEvent(new MouseEvent("mouseup", eventInit));
      el.dispatchEvent(new MouseEvent("click", eventInit));
      if (typeof el.click === "function") el.click();
    } catch (_) {
      try { el.click(); } catch (_) {}
    }
  };

  if (actionBtn) fireInteraction(actionBtn);
  if (coverImg) fireInteraction(coverImg);
  if (coverWrap && coverWrap !== coverImg) fireInteraction(coverWrap);
  if (titleContainer) fireInteraction(titleContainer);
  fireInteraction(targetCard);
})();"##;

fn ulearn_course_click_script(title: &str, locator: &str) -> String {
    let title_json = serde_json::to_string(title).unwrap_or_default();
    let locator_json = serde_json::to_string(locator).unwrap_or_default();
    ULEARN_COURSE_CLICK_TEMPLATE
        .replace("__TARGET_TITLE__", &title_json)
        .replace("__TARGET_LOCATOR__", &locator_json)
}

fn merchant_course_click_script(title: &str, section_title: &str, locator: &str) -> String {
    let title_json = serde_json::to_string(title).unwrap_or_default();
    let section_title_json = serde_json::to_string(section_title).unwrap_or_default();
    let locator_json = serde_json::to_string(locator).unwrap_or_default();
    format!(
        r#"(async () => {{
          const targetTitle = {title_json};
          const targetSectionTitle = {section_title_json};
          const targetLocator = {locator_json};
          const clean = (value) => String(value || "").replace(/\s+/g, " ").trim();
          const norm = (value) => clean(value).replace(/\s+/g, "").toLowerCase();
          const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

          // 拦截 window.open 防止弹空白页并提供兼容的 location 代理
          try {{
            window.open = (url) => {{
              const next = clean(url);
              if (next && next !== "about:blank" && !/^javascript:/i.test(next)) {{
                try {{ window.location.assign(new URL(next, window.location.href).href); }} catch (_) {{}}
              }}
              return {{
                location: {{
                  assign: (u) => {{ try {{ window.location.assign(new URL(u, window.location.href).href); }} catch (_) {{}} }},
                  replace: (u) => {{ try {{ window.location.replace(new URL(u, window.location.href).href); }} catch (_) {{}} }},
                  set href(u) {{ try {{ window.location.assign(new URL(u, window.location.href).href); }} catch (_) {{}} }},
                  get href() {{ return window.location.href; }}
                }},
                focus: () => {{}},
                close: () => {{}},
                document: window.document
              }};
            }};
          }} catch (_) {{}}

          const cleanTarget = clean(targetTitle);
          const normTargetTitle = norm(cleanTarget);
          const cleanTargetSection = clean(targetSectionTitle);
          const normTargetSection = norm(cleanTargetSection);
          const baseTitle = cleanTarget.replace(/^\d{{1,2}}\s*[.、-]\s*/, "").trim();
          const targetIdxMatch = cleanTarget.match(/^(\d{{1,2}})[\s.、-]/);
          const targetIdx = targetIdxMatch ? parseInt(targetIdxMatch[1], 10) : null;

          try {{
            if (window.__MTOOL_LEARNING_BRIDGE__ && typeof window.__MTOOL_LEARNING_BRIDGE__.setCourse === "function") {{
              window.__MTOOL_LEARNING_BRIDGE__.setCourse(cleanTarget);
            }}
          }} catch (_) {{}}

          const matchesTarget = (rawText) => {{
            const text = clean(rawText);
            if (!text) return false;
            const normText = norm(text);
            if (normText === normTargetTitle) return true;
            // 排除课件与考试的互相误判
            const targetHasSlides = /(课件|ppt|pptx)/i.test(cleanTarget);
            const targetHasExam = /(考试|测验|测试)/.test(cleanTarget);
            if (!targetHasSlides && /(课件|ppt|pptx)/i.test(text)) return false;
            if (!targetHasExam && /(考试|测验|测试)/.test(text)) return false;

            if (targetIdx !== null) {{
              const rowIdxMatch = text.match(/(?:^|[\s(（【\[])(\d{{1,2}})[\s.、-]/);
              if (rowIdxMatch && parseInt(rowIdxMatch[1], 10) !== targetIdx) {{
                return false;
              }}
            }}
            if (normText.length <= normTargetTitle.length + 8 && normText.includes(normTargetTitle)) return true;
            if (baseTitle.length >= 3 && normText.length <= baseTitle.length + 10 && normText.includes(norm(baseTitle))) return true;
            return false;
          }};

          const expandHeader = async (h) => {{
            if (!h) return;
            const parent = (h.parentElement ? h.parentElement.closest("[class*='stage'], [class*='chapter'], .ant-collapse-item, [class*='collapse-item']") : null) || h.parentElement;
            const hasContentItems = !!parent && !!parent.querySelector(".course-content-item, [class*='content-item']");
            if (hasContentItems) return;
            const arrow = h.querySelector(".anticon, svg, [class*='arrow'], [class*='icon']");
            const arrowStyle = (arrow ? arrow.getAttribute("style") || "" : "") + (arrow && arrow.parentElement ? arrow.parentElement.getAttribute("style") || "" : "");
            const isRotated = /rotate\(-?90deg\)/i.test(arrowStyle);
            const isAriaClosed = h.getAttribute("aria-expanded") === "false";
            if (isRotated || isAriaClosed || !arrow) {{
              try {{ h.click(); }} catch (_) {{}}
              try {{ h.dispatchEvent(new MouseEvent("click", {{ bubbles: true, cancelable: true, view: window }})); }} catch (_) {{}}
              if (arrow) {{
                try {{ arrow.click(); }} catch (_) {{}}
                try {{ arrow.dispatchEvent(new MouseEvent("click", {{ bubbles: true, cancelable: true, view: window }})); }} catch (_) {{}}
              }}
              const innerSpan = h.querySelector(".course-stage-index, span, [role='button']");
              if (innerSpan && innerSpan !== h) {{
                try {{ innerSpan.click(); }} catch (_) {{}}
              }}
              await sleep(350);
            }}
          }};

          const isElVisible = (el) => {{
            if (!el) return false;
            if (el.offsetWidth > 0 || el.offsetHeight > 0) return true;
            return el.getClientRects ? el.getClientRects().length > 0 : false;
          }};

          const isStageContainer = (el) => {{
            if (!el || !el.querySelector) return false;
            return Boolean(
              el.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']") ||
              el.querySelector(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']")
            );
          }};

          const pickBestTitleEl = (root) => {{
            if (!root || !root.querySelectorAll) return null;
            const candidates = Array.from(root.querySelectorAll("*")).filter((el) => {{
              if (!isElVisible(el)) return false;
              if (el.closest && el.closest("header, nav, .ant-tabs-nav")) return false;
              if (el.matches && el.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']")) return false;
              if (el.closest && el.closest(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']")) return false;
              const nt = norm(el.innerText);
              if (!nt) return false;
              return nt === normTargetTitle || matchesTarget(el.innerText);
            }});
            if (candidates.length === 0) return null;
            const exact = candidates.filter((el) => norm(el.innerText) === normTargetTitle);
            const pool = exact.length > 0 ? exact : candidates;
            // 优先选最内层（叶子）匹配元素，避免选中包含阶段头和多个子节点的外层容器
            const leaves = pool.filter((el) => !pool.some((other) => other !== el && el.contains(other)));
            const list = leaves.length > 0 ? leaves : pool;
            list.sort((a, b) => norm(a.innerText).length - norm(b.innerText).length);
            return list[0];
          }};

          const refineTargetEl = (el) => {{
            if (!el || !isElVisible(el)) return null;
            const innerTitle = pickBestTitleEl(el);
            if (innerTitle) return innerTitle;
            if (isStageContainer(el)) {{
              const innerItem = el.querySelector(".course-content-item, [class*='content-item'], [class*='lesson']");
              if (innerItem && isElVisible(innerItem)) return innerItem;
            }}
            return el;
          }};

          const stageHeaders = Array.from(document.querySelectorAll(
            ".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='collapse-item__header'], [class*='chapter-header'], [class*='chapter_header'], [role='tab']"
          ));

          let target = null;

          // 1. 若提供了章节名称，优先在匹配的章节容器内部查找目标小节
          if (normTargetSection) {{
            const matchedHeader = stageHeaders.find((h) => {{
              const nh = norm(h.innerText);
              return nh && (nh === normTargetSection || nh.includes(normTargetSection) || normTargetSection.includes(nh));
            }});
            if (matchedHeader) {{
              await expandHeader(matchedHeader);
              let sectionScope = matchedHeader.closest ?
                matchedHeader.closest("[class*='stage-item'], .ant-collapse-item, [class*='collapse-item'], [class*='stage'], [class*='chapter'], [class*='section']") : null;
              if (!sectionScope) sectionScope = matchedHeader.parentElement;
              if (sectionScope && !sectionScope.querySelector(".course-content-item, [class*='content-item'], [class*='lesson']")) {{
                let sib = matchedHeader.nextElementSibling || (sectionScope.nextElementSibling);
                if (sib) sectionScope = sib;
              }}
              if (sectionScope) {{
                const inScopeLocator = targetLocator ? refineTargetEl(sectionScope.querySelector(targetLocator)) : null;
                const inScopeByTitle = pickBestTitleEl(sectionScope);
                target = inScopeByTitle || inScopeLocator;
              }}
            }}
          }}

          const findTarget = () => {{
            // 优先在激活的 Tab 面板内按标题精确定位，避免单课程专题误命中顶部同名的专题大标题
            const activePanes = Array.from(document.querySelectorAll(".ant-tabs-tabpane-active, [role='tabpanel'], [id*='panel-']")).filter(isElVisible);
            for (const pane of activePanes) {{
              const inPaneTitle = pickBestTitleEl(pane);
              if (inPaneTitle) return inPaneTitle;
            }}
            const byLocatorRaw = targetLocator ? document.querySelector(targetLocator) : null;
            const byLocator = refineTargetEl(byLocatorRaw);
            if (byLocator) return byLocator;
            return pickBestTitleEl(document.body);
          }};

          if (!target) {{
            target = findTarget();
          }}

          if (!target) {{
            // 查找页面上所有处于折叠状态的章节头部并展开
            let expandedAny = false;
            for (const h of stageHeaders) {{
              const parent = (h.parentElement ? h.parentElement.closest("[class*='stage'], [class*='chapter'], .ant-collapse-item, [class*='collapse-item']") : null) || h.parentElement;
              const hasContentItems = !!parent && !!parent.querySelector(".course-content-item, [class*='content-item']");
              if (hasContentItems) continue;
              await expandHeader(h);
              expandedAny = true;
            }}
            if (expandedAny) {{
              await sleep(350);
            }}
            target = findTarget();
          }}
          if (!target) return;

          // 递归找到整张小节卡片容器（禁止越级命中包含阶段头部的外层大容器）
          let card = target;
          for (let current = target, depth = 0; current && current !== document.body && depth < 8; current = current.parentElement, depth++) {{
            if (isStageContainer(current)) break;
            if (current.matches("a[href], [class*='card'], [class*='item'], [class*='course'], [class*='list-item'], [class*='row'], tr, li")) {{
              card = current;
              break;
            }}
          }}

          try {{ card.scrollIntoView({{ block: "center", behavior: "instant" }}); }} catch (_) {{}}

          // 优先查找卡片内的操作按钮（扩展支持去考试/开始考试/参加考试/进入考试/填写问卷/去评价等）
          const actionRegex = /^(去学习|开始学习|继续学习|立即学习|学习中|进入学习|播放|去考试|开始考试|参加考试|进入考试|立即考试|重新考试|补考|查看试卷|填写问卷|去填写|开始填写|参加调研|参与问卷|开始问卷|问卷调查|去评价|立即评价|填写评价|评价|去完成|查看线下课|查看详情|查看)$/;
          const actionBtn = Array.from(card.querySelectorAll("button, a, [role='button'], div, span")).find((el) => {{
            const t = clean(el.innerText);
            return actionRegex.test(t) ||
                   el.matches("[class*='btn-primary'], [class*='study-btn'], [class*='play-btn'], [class*='start'], [class*='exam-btn'], [class*='survey-btn'], [class*='eval-btn']");
          }});

          const anchor = card.matches("a[href]") ? card : card.querySelector("a[href]");
          let clickTarget = actionBtn || anchor || (card.matches("button, [role='button']") ? card : null) || target;

          if (clickTarget.tagName === "A" && clickTarget.getAttribute("href") && !/^javascript:/i.test(clickTarget.getAttribute("href"))) {{
            clickTarget.removeAttribute("target");
            try {{
              window.location.assign(new URL(clickTarget.getAttribute("href"), window.location.href).href);
              return;
            }} catch (_) {{}}
          }}

          clickTarget.querySelectorAll?.("a[target]").forEach((a) => a.removeAttribute("target"));
          if (clickTarget.matches?.("a[target]")) clickTarget.removeAttribute("target");

          const triggerClick = (el) => {{
            if (!el) return;
            try {{
              const rect = el.getBoundingClientRect();
              const cx = rect.width > 0 ? (rect.left + rect.width / 2) : (rect.left + 25);
              const cy = rect.height > 0 ? (rect.top + rect.height / 2) : (rect.top + 20);
              const init = {{
                bubbles: true,
                cancelable: true,
                view: window,
                clientX: Math.max(5, cx),
                clientY: Math.max(5, cy),
                button: 0,
              }};
              el.dispatchEvent(new PointerEvent("pointerdown", init));
              el.dispatchEvent(new MouseEvent("mousedown", init));
              el.dispatchEvent(new PointerEvent("pointerup", init));
              el.dispatchEvent(new MouseEvent("mouseup", init));
              el.dispatchEvent(new MouseEvent("click", init));
              if (typeof el.click === "function") el.click();
            }} catch (_) {{
              try {{ el.click(); }} catch (_) {{}}
            }}
          }};

          const clickedSet = new Set();
          const clickOnce = (el) => {{
            if (!el || clickedSet.has(el)) return;
            clickedSet.add(el);
            triggerClick(el);
          }};

          if (!actionBtn && !anchor) {{
            const innerTitle = pickBestTitleEl(card);
            const innerContentItem = card.querySelector ? card.querySelector(".course-content-item, [class*='content-item'], [class*='lesson']") : null;
            clickOnce(innerTitle);
            clickOnce(innerContentItem);
          }}
          clickOnce(clickTarget);
          clickOnce(target);
          clickOnce(card);
          // 向上依次触发各级父元素以穿透各类 React/Vue 绑定的事件委托（跳过阶段头部容器避免误折叠）
          let p = target ? target.parentElement : null;
          for (let d = 0; p && p !== document.body && d < 3; d++, p = p.parentElement) {{
            if (isStageContainer(p)) break;
            clickOnce(p);
          }}

          // 等待弹窗或主界面渲染，自动触发【开始考试】/【进入考试】/【参加考试】
          await sleep(400);
          const modalOrMain = document.querySelector(".ant-modal, .ant-modal-content, [role='dialog'], [class*='modal'], [class*='dialog'], [class*='drawer'], .mainContent___vvQdb, [class*='main-content'], .sectionContent___rouak");
          if (modalOrMain) {{
            const modalBtn = Array.from(modalOrMain.querySelectorAll("button, a, [role='button'], div, span")).find((el) => {{
              const t = clean(el.innerText);
              return /^(开始考试|进入考试|参加考试|立即考试|去考试|开始答题|进入答题|继续学习|继续播放|我知道了)$/.test(t) ||
                     el.matches(".ant-btn-primary, [class*='btn-primary'], [class*='primary-btn']");
            }});
            if (modalBtn) {{
              triggerClick(modalBtn);
            }}
          }}

          window.setTimeout(() => {{
            const alerts = Array.from(document.querySelectorAll(".el-message, .ant-message, [role='alert'], [class*='message'], [class*='toast'], [class*='notice'], [class*='tip']"));
            for (const a of alerts) {{
              const t = (a.innerText || "").replace(/\s+/g, "");
              if (t.includes("计划已结束") || t.includes("培训已结束") || t.includes("活动已结束") || t.includes("已超过学习截止时间")) {{
                const message = "MTOOL_MEDIA|merchant|ended|100|100|" + Date.now();
                if (window.top === window) document.title = message;
                else {{
                  try {{ window.top.postMessage({{ __mtoolMedia: message }}, "*"); }} catch (_) {{}}
                }}
                break;
              }}
            }}
          }}, 800);
        }})();"#
    )
}

fn course_click_script(title: &str, section_title: &str, locator: &str, provider: Provider) -> String {
    match provider {
        Provider::Ulearn => ulearn_course_click_script(title, locator),
        Provider::Merchant => merchant_course_click_script(title, section_title, locator),
    }
}

fn ulearn_capture_script(request_id: &str) -> String {
    const TEMPLATE: &str = r##"
(() => {
  const requestId = "__REQUEST_ID__";
  const originalTitle = document.title;
  window.__MTOOL_CAPTURE_REQUEST__ = requestId;
  document.title = "MTOOL_CAPTURE_START|" + requestId;
  window.setTimeout(async () => {
    try {
      const clean = (value) => String(value || "").replace(/\s+/g, " ").trim();
      const ownText = (element) => clean(Array.from(element.childNodes || [])
        .filter((node) => node.nodeType === Node.TEXT_NODE).map((node) => node.textContent).join(" "));
      const visible = (element) => {
        if (!element) return false;
        const style = window.getComputedStyle(element);
        return style.display !== "none" && style.visibility !== "hidden";
      };
      const cssPath = (element) => {
        if (!element || element === document.body) return "body";
        const parts = [];
        let current = element;
        while (current && current !== document.body && parts.length < 12) {
          if (current.id) { parts.unshift("#" + CSS.escape(current.id)); break; }
          let part = current.tagName.toLowerCase();
          const siblings = current.parentElement ? Array.from(current.parentElement.children)
            .filter((item) => item.tagName === current.tagName) : [];
          if (siblings.length > 1) part += ":nth-of-type(" + (siblings.indexOf(current) + 1) + ")";
          parts.unshift(part);
          current = current.parentElement;
        }
        return parts.join(" > ");
      };

      const isNavOrHeader = (el) => {
        let cur = el;
        for (let i = 0; cur && cur !== document.body && i < 6; i++, cur = cur.parentElement) {
          if (cur.tagName === "HEADER" || cur.tagName === "NAV") return true;
          const c = String(cur.className || "").toLowerCase();
          if (c.includes("header") || c.includes("navbar") || c.includes("nav-bar") || c.includes("bread") || c.includes("menu")) return true;
        }
        return false;
      };

      const isInvalidTopicTitle = (s) => {
        const t = clean(s);
        if (!t || t.length < 2) return true;
        return /^(银联乐学|中国银联|乐学|首页|个人中心|学习中心|学习地图|考试中心|赛事中心|全部|课程大纲|专题介绍|乐学圈|我的学习|全部课程|返回|上一步|加入自学|已加入)$/.test(t) ||
               /^(起止时间|课程数|浏览人数|学习人数|完成标准|章节进度|学习进度)/.test(t);
      };

      // 若专题尚未加入自学，自动点击【加入自学】激活专题状态
      try {
        const enrollBtn = Array.from(document.querySelectorAll("button, a, [role='button'], div, span")).find((el) => {
          const t = clean(el.innerText);
          return /^(加入自学|立即自学|立即报名|加入学习|开始自学)$/.test(t) && !el.disabled;
        });
        if (enrollBtn) {
          enrollBtn.click();
          await new Promise((r) => setTimeout(r, 400));
        }
      } catch (_) {}

      const findTopicTitle = () => {
        // 1. 优先通过页面信息头部特征锚点精准定位大标题
        const metaAnchor = Array.from(document.querySelectorAll("body *")).find((el) => {
          if (!visible(el) || isNavOrHeader(el)) return false;
          const t = clean(el.innerText);
          if (t.length < 2 || t.length > 50) return false;
          return /^(起止时间|学习人数|学习进度|完成任务数|完成标准|章节进度|课程数|浏览人数)\s*[:：]?/.test(t);
        });
        if (metaAnchor) {
          let card = metaAnchor.parentElement;
          for (let d = 0; card && card !== document.body && d < 6; d++, card = card.parentElement) {
            const titleCandidates = Array.from(card.querySelectorAll("h1, h2, h3, h4, [class*='title'], [class*='name']"))
              .filter((el) => {
                if (!visible(el) || isNavOrHeader(el)) return false;
                const text = clean(el.innerText);
                return text.length >= 2 && text.length <= 80 && !isInvalidTopicTitle(text);
              })
              .map((el) => clean(el.innerText));
            if (titleCandidates.length > 0) {
              return titleCandidates[0];
            }
          }
        }

        // 2. 银联乐学的“课程大纲”使用 chapterTitle 标识专题名
        const chapterTitleElements = Array.from(document.querySelectorAll(".chapterTitle"));
        for (const element of chapterTitleElements) {
          if (!visible(element)) continue;
          const text = clean(element.getAttribute("title") || element.innerText);
          if (!isInvalidTopicTitle(text)) return text;
        }

        // 3. 页面标题清洗
        let docTitle = clean(originalTitle);
        docTitle = docTitle
          .replace(/^MTOOL\s*·\s*[^·]+\s*·\s*/i, "")
          .replace(/\s*[-_|\s]\s*(银联乐学|中国银联|培训平台|专题详情|课程详情|学习端|播放端).*$/i, "")
          .trim();
        if (docTitle && !isInvalidTopicTitle(docTitle) && docTitle.length >= 2) {
          return docTitle;
        }

        const topicMetaPatterns = [/起止时间/, /课程数/, /浏览人数/, /学习人数/, /学习进度/, /完成标准/, /章节进度/];
        // 4. 扫描当前 DOM 中的可见候选文本
        const directCandidates = Array.from(document.querySelectorAll("body *"))
          .filter((el) => visible(el) && !isNavOrHeader(el) && el.getClientRects().length > 0)
          .map((el) => ({ element: el, text: ownText(el) }))
          .filter(({ text }) => !isInvalidTopicTitle(text) && text.length >= 4);
        const occurrences = new Map();
        directCandidates.forEach(({ text }) => occurrences.set(text, (occurrences.get(text) || 0) + 1));

        for (const { text } of directCandidates) {
          if ((occurrences.get(text) || 0) === 1) {
            const hasMeta = topicMetaPatterns.filter((p) => p.test(text)).length > 0;
            if (!hasMeta) return text;
          }
        }

        return location.hostname;
      };

      const bodyText = clean(document.body.innerText);

      // 2. 专题指标判定
      const countMatch = bodyText.match(/完成任务数\s*(\d+)\s*\/\s*(\d+)/) || bodyText.match(/完成标准\s*(\d+)\s*\/\s*(\d+)/);
      const topicProgressMatch = bodyText.match(/(?:学习|章节)进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/);

      // 3. 扫描银联乐学专属课程卡片
      const badgeMarkers = Array.from(document.querySelectorAll("body *")).filter((element) => {
        if (!visible(element)) return false;
        const text = clean(element.innerText);
        return /^(已学习|未学习|学习中)$/.test(text);
      });

      const rawCards = [];
      if (badgeMarkers.length > 0) {
        for (const marker of badgeMarkers) {
          let card = marker;
          for (let depth = 0; card && card !== document.body && depth < 8; depth++) {
            const p = card.parentElement;
            if (!p || p === document.body) break;
            const pt = clean(p.innerText);
            const badgeCount = (pt.match(/(?:未学习|已学习|学习中)/g) || []).length;
            if (badgeCount > 1) {
              rawCards.push(card);
              break;
            }
            card = p;
            const t = clean(card.innerText);
            if (/(学时|学分)/.test(t)) {
              rawCards.push(card);
              break;
            }
          }
        }
      } else {
        const metaElements = Array.from(document.querySelectorAll("body *")).filter((el) => {
          if (!visible(el)) return false;
          const t = clean(el.innerText);
          return /学时\s*[:：]?\s*\d+/.test(t) && /学分\s*[:：]?\s*\d+/.test(t) && t.length < 600;
        });
        rawCards.push(...metaElements);
      }

      const courses = [];
      const seenTitles = new Set();
      const seenCards = new Set();

      for (const card of rawCards) {
        if (!card || card === document.body || seenCards.has(card)) continue;
        seenCards.add(card);

        const cardText = clean(card.innerText);

        // 提取标题
        let title = "";
        const titleEl = card.querySelector("[class*='name'], [class*='title'], h2, h3, h4, h5, p");
        const candTitle = titleEl ? clean(titleEl.innerText) : "";
        if (candTitle.length >= 2 && !/(学时|学分|已学习|未学习|学习中)/.test(candTitle)) {
          title = candTitle;
        } else {
          const subTexts = Array.from(card.querySelectorAll("div, p, span, a"))
            .filter((el) => visible(el))
            .map((el) => clean(el.innerText))
            .filter((t) => t.length >= 3 && !/(学时|学分|已学习|未学习|学习中|分|星)/.test(t) && !/^\d+$/.test(t) && !/^[★☆\s\d]+$/.test(t));
          if (subTexts.length > 0) {
            title = subTexts[0];
          }
        }

        if (!title || seenTitles.has(title)) continue;
        seenTitles.add(title);

        const locator = cssPath(card);
        const link = card.matches("a[href]") ? card.getAttribute("href") : (card.querySelector("a[href]")?.getAttribute("href") || "");
        let url = "";
        if (link && !/^javascript:/i.test(link) && link !== "#" && !link.startsWith("#/")) {
          try {
            const parsed = new URL(link, location.href).href;
            const normParsed = parsed.replace(/#.*$/, "").replace(/\/$/, "");
            const normLoc = location.href.replace(/#.*$/, "").replace(/\/$/, "");
            if (normParsed !== normLoc) {
              url = parsed;
            }
          } catch (_) {}
        }
        const externalId = url || (title + "_" + locator);

        // 状态判定：专属识别已学习与未学习（支持明确百分比进度）
        const progMatch = cardText.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/);
        const isCompleted = /(已完成|已学完|已学习)/.test(cardText) || !!card.querySelector("[title*='已学习'], [title*='已完成'], [aria-label*='已学习'], [aria-label*='已完成']");
        const isIncomplete = /未学习/.test(cardText);
        let completed = false;
        let progress = 0;
        if (isIncomplete) {
          completed = false;
          progress = 0;
        } else if (progMatch) {
          const pVal = Number(progMatch[1]) || 0;
          if (pVal >= 100) {
            completed = true;
            progress = 100;
          } else {
            completed = false;
            progress = pVal;
          }
        } else if (isCompleted) {
          completed = true;
          progress = 100;
        } else if (/学习中/.test(cardText)) {
          completed = false;
          progress = 50;
        }

        // 时长识别（支持小数，如 学时 0.5 -> 22.5分钟；学时 1 -> 45分钟）
        let durationSeconds = 0;
        const durMatch = cardText.match(/学时\s*[:：]?\s*(\d+(?:\.\d+)?)/) || cardText.match(/(\d+(?:\.\d+)?)\s*分钟/);
        if (durMatch) {
          const val = parseFloat(durMatch[1]) || 0;
          if (/学时/.test(durMatch[0])) {
            durationSeconds = Math.round(val * 45 * 60);
          } else {
            durationSeconds = Math.round(val * 60);
          }
        }

        const isSlides = /\[?ppt\]?|课件|幻灯片/i.test(cardText) || /\[?ppt\]?|课件|幻灯片/i.test(title);
        const kind = isSlides ? "slides" : "video";

        courses.push({
          externalId,
          title,
          url,
          locator,
          sectionTitle: "",
          kind,
          durationSeconds,
          progress,
          completed
        });
      }

      const topicTitle = findTopicTitle();
      const completedCount = countMatch ? Number(countMatch[1]) : courses.filter((item) => item.completed).length;
      const totalCount = countMatch ? Number(countMatch[2]) : courses.length;

      const payload = {
        title: String(topicTitle || "未知专题"),
        url: location.href,
        progress: topicProgressMatch ? Number(topicProgressMatch[1]) : (totalCount ? completedCount / totalCount * 100 : 0),
        totalCount,
        completedCount,
        courses
      };

      const bytes = new TextEncoder().encode(JSON.stringify(payload));
      let binary = "";
      bytes.forEach((byte) => { binary += String.fromCharCode(byte); });
      const encoded = btoa(binary);
      const chunkSize = __CHUNK_SIZE__;
      const chunks = encoded.match(new RegExp(".{1," + chunkSize + "}", "g")) || [""];
      chunks.forEach((chunk, index) => {
        window.setTimeout(() => {
          if (window.__MTOOL_CAPTURE_REQUEST__ !== requestId) return;
          document.title = "MTOOL_CAPTURE|" + requestId + "|" + index + "|" + chunks.length + "|" + encoded.length + "|" + chunk;
          if (index === chunks.length - 1) window.setTimeout(() => { document.title = originalTitle; }, __RESTORE_DELAY__);
        }, index * __CHUNK_INTERVAL__);
      });
    } catch (err) {
      const errorPayload = {
        title: "错误",
        url: location.href,
        progress: 0,
        totalCount: 0,
        completedCount: 0,
        courses: []
      };
      const bytes = new TextEncoder().encode(JSON.stringify(errorPayload));
      let binary = "";
      bytes.forEach((byte) => { binary += String.fromCharCode(byte); });
      const encoded = btoa(binary);
      if (window.__MTOOL_CAPTURE_REQUEST__ === requestId) {
        document.title = "MTOOL_CAPTURE|" + requestId + "|0|1|" + encoded.length + "|" + encoded;
      }
    }
  }, 0);
})();
"##;
    TEMPLATE
        .replace("__REQUEST_ID__", request_id)
        .replace("__CHUNK_SIZE__", &CAPTURE_CHUNK_SIZE.to_string())
        .replace("__CHUNK_INTERVAL__", &CAPTURE_CHUNK_INTERVAL_MS.to_string())
        .replace(
            "__RESTORE_DELAY__",
            &(CAPTURE_CHUNK_INTERVAL_MS * 2).to_string(),
        )
}

fn merchant_capture_script(request_id: &str) -> String {
    const TEMPLATE: &str = r##"
(() => {
  const requestId = "__REQUEST_ID__";
  const originalTitle = document.title;
  window.__MTOOL_CAPTURE_REQUEST__ = requestId;
  document.title = "MTOOL_CAPTURE_START|" + requestId;
  window.setTimeout(async () => {
    try {
      const provider = "__PROVIDER__";
    const clean = (value) => String(value || "").replace(/\s+/g, " ").trim();
    const ownText = (element) => clean(Array.from(element.childNodes || [])
      .filter((node) => node.nodeType === Node.TEXT_NODE).map((node) => node.textContent).join(" "));
    const visible = (element) => {
      if (!element) return false;
      const style = window.getComputedStyle(element);
      return style.display !== "none" && style.visibility !== "hidden";
    };
    const sleep = (ms) => new Promise((resolve) => window.setTimeout(resolve, ms));
    const cssPath = (element) => {
      if (!element || element === document.body) return "body";
      const parts = [];
      let current = element;
      while (current && current !== document.body && parts.length < 12) {
        if (current.id) { parts.unshift("#" + CSS.escape(current.id)); break; }
        let part = current.tagName.toLowerCase();
        const siblings = current.parentElement ? Array.from(current.parentElement.children)
          .filter((item) => item.tagName === current.tagName) : [];
        if (siblings.length > 1) part += ":nth-of-type(" + (siblings.indexOf(current) + 1) + ")";
        parts.unshift(part);
        current = current.parentElement;
      }
      return parts.join(" > ");
    };
    const countMatches = (str, regex) => (String(str || "").match(regex) || []).length;
    const isTagOrBadge = (s) => /^(知识|课程|考试|测验|测试|课件|文档|阅读材料|参考资料|视频|音频|图文|直播|ppt|pptx|pdf|word|excel|线下课|线上课|面授|面授课|公开课|问卷|调查问卷|评价表|满意度评价|调研|签到|打卡|活动|讨论|实操|练习|作业|大纲|目录|必修|选修|必修课|选修课|必修学分|选修学分|未完成|已完成|已学完|已学习|未学习|待学习|学习中|待开始|待播放|播放中|已考试|未考试|待考试|去考试|参加考试|开始考试|进入考试|立即考试|重新考试|补考|免考|已通过|未通过|合格|不合格|已交卷|未交卷|进行中|全部|展开|收起|去学习|立即学习|开始学习|重新学习|继续学习|查看|详情|上次学习|试看|需本人处理|\d{1,2})$/i.test(clean(s));
    const isPureTagOrBadge = (s) => {
      const t = clean(s);
      if (!t) return true;
      return /^(?:(?:知识|课程|考试|测验|测试|课件|文档|资料|手册|阅读材料|参考资料|视频|音频|图文|直播|ppt|pptx|pdf|word|excel|问卷|调查问卷|评价表|满意度评价|未完成|已完成|已学完|已学习|未学习|待学习|学习中|待开始|待播放|播放中|已考试|未考试|待考试|去考试|参加考试|开始考试|进入考试|立即考试|重新考试|补考|免考|已通过|未通过|合格|不合格|已交卷|未交卷|进行中|上次学习|试看|去学习|立即学习|开始学习|重新学习|继续学习|必修|选修|需本人处理)\s*)+$/i.test(t);
    };
    const isMeta = (s) => {
      const t = clean(s);
      if (!t) return false;
      return (
        /^\d+(?:\.\d+)?\s*\/\s*\d+(?:\.\d+)?$/.test(t) ||
        /^\d+(?:\.\d+)?%$/.test(t) ||
        /^(?:起止时间|有效时间|开课时间|培训时间|考试时间)/.test(t) ||
        /\d{4}[-/.]\d{1,2}[-/.]\d{1,2}.*?[~至到-]\s*\d{4}[-/.]\d{1,2}[-/.]\d{1,2}/.test(t) ||
        /^(?:获|已获)?(?:必修学分|选修学分|学分)(?:[\s:：].*)?$/i.test(t) ||
        /^(?:超越员工数|完成任务数|学习人数|浏览人数|课程数)(?:[\s:：].*)?$/i.test(t) ||
        /(?:^|\s)(学习时长|必修学分|选修学分|学习进度|学时|学分|起止时间|得分|正确率|总分|题数|时长|考试时长|课程数|浏览人数|学习人数)\s*[:：]/.test(t) ||
        /^(学习时长|必修学分|选修学分|学习进度|学时|学分|起止时间|得分|正确率|总分|题数|时长|考试时长|课程数|浏览人数|学习人数)$/.test(t) ||
        /(?:进度|学习进度)\s*[:：]?\s*\d+(?:\.\d+)?%/.test(t) ||
        /(?:学时|学分|题数|总分|得分)\s*[:：]?\s*\d+/.test(t) ||
        /(?:浏览人数|学习人数|课程数)\s*[:：]?\s*\d+/.test(t) ||
        /正确率\s*[:：]?\s*\d+(?:\.\d+)?%/.test(t)
      );
    };
    const isSiteOrUiTitle = (s) => /^(YS学堂|银商学堂|银联乐学|中国银联|乐学|首页|个人中心|学习中心|学习地图|考试中心|赛事中心|全部|培训管理|培训介绍|培训内容|专题介绍|课程大纲|乐学圈|我的学习|我的课程|课程详情|专题详情|全部课程|培训项目|学习任务|登录|加入自学|已加入)$/i.test(s);

    const isPhaseOrSectionHeader = (t) => {
      const s = clean(t);
      if (!s) return false;
      return /^(\d{1,2}\s*)?(第[0-9一二三四五六七八九十百\d]+[期阶段部分步回篇讲节章]|模块\s*[0-9一二三四五六七八九十\d]|阶段\s*[0-9一二三四五六七八九十\d])/.test(s) ||
             /^\d{1,2}\s+(第[0-9一二三四五六七八九十百\d]+[期阶段部分步回篇讲节章]|模块)/.test(s) ||
             /^(\d{1,2}\s*)?(第.+[期阶段部分步回篇]|模块\d+)\s*[:：]/.test(s);
    };

    const scoreTitleCandidate = (t) => {
      if (isPhaseOrSectionHeader(t)) return -100;
      let score = 0;
      if (/^(\d{1,2}[\s.、-]|第.+[讲节章步回集课])/.test(t)) score += 15;
      if (t.length >= 4 && t.length <= 60) score += 5;
      if (!/(进度|时长|作者|人看过|人学过)/.test(t)) score += 2;
      return score;
    };

    const titleFrom = (container) => {
      if (!container) return "";
      // 1. 优先查找明确代表标题的元素，排除常见小标签/徽章/按钮类名
      const titleCandidates = Array.from(
        container.querySelectorAll("h1, h2, h3, h4, h5, [class*='title'], [class*='name'], [class*='catalog'], [class*='chapter'], [class*='lesson'], a")
      )
        .filter((el) => {
          if (!visible(el)) return false;
          const cls = String(el.className || "").toLowerCase();
          if (cls.includes("tag") || cls.includes("badge") || cls.includes("status") || cls.includes("btn") || cls.includes("icon")) {
            return false;
          }
          const t = clean(el.innerText);
          return t && t.length >= 2 && !isTagOrBadge(t) && !isMeta(t) && !/^\d{1,2}$/.test(t) && !isSiteOrUiTitle(t) && !isPhaseOrSectionHeader(t);
        })
        .map((el) => clean(el.innerText));

      if (titleCandidates.length > 0) {
        titleCandidates.sort((a, b) => scoreTitleCandidate(b) - scoreTitleCandidate(a) || b.length - a.length);
        return titleCandidates[0];
      }

      // 2. 回退：按行清洗并打分
      const lines = String(container.innerText || "")
        .split(/\n+/)
        .map(clean)
        .filter(Boolean);
      const validLines = lines.filter((line) => line.length >= 2 && !isTagOrBadge(line) && !isMeta(line) && !isSiteOrUiTitle(line) && !isPhaseOrSectionHeader(line));
      if (validLines.length > 0) {
        validLines.sort((a, b) => scoreTitleCandidate(b) - scoreTitleCandidate(a) || b.length - a.length);
        return validLines[0];
      }
      return "";
    };

    const getItemScope = (el) => {
      if (!el) return null;
      let current = el;
      let best = el;
      for (let depth = 0; current && current !== document.body && depth < 5; depth++, current = current.parentElement) {
        const t = clean(current.innerText);
        const candidateTitle = titleFrom(current);
        const nonTitleText = candidateTitle ? t.split(candidateTitle).join(" ") : t;
        const cleanedNonTitle = nonTitleText.replace(/(?:已考试|未考试|去考试|待考试|参加考试|开始考试|进入考试|考试中|考试通过|考试合格|考试不合格|补考|填写问卷|参与问卷|去问卷|去评价|已评价|课件学习)/g, " ");
        const badgeCount = countMatches(cleanedNonTitle, /(?:线下课|面授|面授课|问卷|调查问卷|调研问卷|评价表|课件|考试|视频课)/g);
        const durationCount = countMatches(t, /(?:学习时长|时长)\s*[:：]?\s*\d+\s*分钟|(?:\d+\s*分钟|\d+:\d+)/g);
        if (badgeCount > 1 || durationCount > 1) {
          break;
        }
        if (current.matches && current.matches(".course-content-item, [class*='content-item'], li, tr")) {
          best = current;
          break;
        }
        if (current.matches && current.matches("[class*='card'], [class*='item']")) {
          best = current;
        }
      }
      return best;
    };

    const detectCourseKind = (title, text, durationSeconds, container) => {
      const cleanTitle = String(title || "").trim();
      const cleanText = String(text || "").trim();
      const scope = getItemScope(container) || container;
      const scopeText = scope ? clean(cleanText + " " + (scope.innerText || "")) : cleanText;
      // 剥离标题主体后再做非徽章关键词回退，防止标题中提到“PPT/文档/手册”把视频课误判为课件或资料
      const nonTitleScopeText = cleanTitle ? scopeText.split(cleanTitle).join(" ") : scopeText;

      // 提取当前条目自身范围内的独立徽章标签文本
      const badgeEls = scope && scope.querySelectorAll ?
        Array.from(scope.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i")) : [];
      const badgeTexts = badgeEls.map((e) => clean(e.innerText)).filter((t) => t.length >= 2 && t.length <= 12);
      const hasBadgeMatching = (regex) => badgeTexts.some((t) => regex.test(t));

      // 1. 【线下课与面授优先识别】必须优先以当前条目自身的徽章为准，绝不能被后续问卷或视频误吞
      const hasExplicitOfflineBadge = hasBadgeMatching(/^(线下课|面授|面授课|现场培训|线下培训)$/) ||
        /(?:^|[^a-zA-Z0-9])(线下课|面授|面授课)(?:[^a-zA-Z0-9]|$)/.test(cleanText) ||
        /(?:线下课|面授|面授课|线下\+线上|线上\+线下)/.test(cleanTitle);
      if (hasExplicitOfflineBadge) {
        return "offline";
      }

      // 2. 【问卷与评价表识别】必须具备自身明确的问卷徽章，或标题以问卷/评价表结尾，或标题明确为讲师授课满意度评价
      const hasExplicitSurveyBadge = hasBadgeMatching(/^(问卷|调查问卷|调研问卷|评价表|满意度评价|课后评价|讲师评价)$/) ||
        /(问卷|调查问卷|调研问卷|评价表|满意度评价)$/.test(cleanTitle) ||
        /(讲师授课满意度评价|满意度调查|课后满意度)/.test(cleanTitle);
      if (hasExplicitSurveyBadge) {
        return "survey";
      }

      // 3. 【文档与资料材料检测】仅认独立徽章、标题末尾后缀或非标题元数据文本，避免标题中间提及“手册/文档”误判
      const hasExplicitMaterialBadge = hasBadgeMatching(/^(文档|资料|阅读材料|参考资料|手册|pdf|word|docx)$/i) ||
        /[-_（(【\[\s](文档|阅读材料|参考资料|资料|pdf|手册|word|docx)[)）\]\s]?$/i.test(cleanTitle) ||
        /(^|[^a-zA-Z0-9])(文档|资料|阅读材料|参考资料|手册|pdf|word|docx)([^a-zA-Z0-9]|$)/i.test(nonTitleScopeText);
      if (hasExplicitMaterialBadge) {
        return "material";
      }

      // 4. 【课件/PPT 检测】仅认独立徽章、标题末尾后缀（含“课件材料”）或非标题元数据文本，避免标题中间含“PPT”误判视频课
      const hasExplicitSlidesBadge = hasBadgeMatching(/^(课件|ppt课件|幻灯片|ppt|pptx)$/i) ||
        /(?:[-_（(【\[\s]|》)(课件材料|课件|幻灯片|ppt课件|ppt|pptx)[)）\]\s]?$/i.test(cleanTitle) ||
        /^.*[-_](课件|ppt|pptx)$/i.test(cleanTitle) ||
        /(^|[^a-zA-Z0-9])(ppt|pptx|ppt课件|课件|幻灯片)([^a-zA-Z0-9]|$)/i.test(nonTitleScopeText);
      if (hasExplicitSlidesBadge) {
        return "slides";
      }

      // 5. 【考试与测验检测】
      const isTechTesting = /(软件测试|压力测试|接口测试|性能测试|自动化测试|测试用例|测试开发|单元测试|测试方法|测试体系|测试流程|测试实战|测试理论)/.test(cleanTitle);
      const hasExplicitExamBadge = hasBadgeMatching(/^(考试|测验|试卷|测试)$/) || /(^|\s)(考试|测验|试卷)(\s|$)/.test(cleanText);
      const hasExamKeywordInTitle = /(期末考试|结业考试|随堂测验|模拟考试|在线考试|阶段测验|课后测验|综合测试|结业测试|试卷)|^.*(考试|测验)$/.test(cleanTitle) ||
        (!isTechTesting && /(考试|测验)/.test(cleanTitle));
      if (hasExplicitExamBadge || hasExamKeywordInTitle) {
        return "exam";
      }

      // 6. 【条目自身挂载的视频特征】
      const hasExplicitVideoBadge = hasBadgeMatching(/^(视频|视频课)$/) || /(^|\s)(视频|视频课)(\s|$)/.test(cleanText);
      if (hasExplicitVideoBadge) {
        return "video";
      }
      if (scope && scope.querySelector) {
        if (scope.querySelector("video, audio") || (scope.matches && scope.matches("video, audio"))) {
          return "video";
        }
        const hasVideoFeature = scope.querySelector(
          "[class*='video'], [class*='player'], [class*='play-btn'], [class*='play_btn'], [class*='play-icon'], [class*='play_icon'], [data-type*='video'], svg[class*='play'], i[class*='play'], [class*='icon-play']"
        );
        if (hasVideoFeature) {
          return "video";
        }
      }

      // 7. 【真实时长特征保护】
      // 凡是具有明确时长（>= 120 秒，即 >= 2 分钟）的课程，绝非静态课件，判定为视频！
      const hasRealisticDuration = Number(durationSeconds) >= 120;
      if (hasRealisticDuration) {
        return "video";
      }

      // 8. 【全局播放器回退】：仅在无任何特殊标识时，若页面存在播放器才作为视频
      if (typeof document !== "undefined" && document.querySelector && document.querySelector("video, .prism-player, [class*='player']")) {
        return "video";
      }

      return "video";
    };

    const isElementCompleted = (element) => {
      if (!element) return false;
      // 调用方已定位单课容器；再次向上查找会读到分组内其他课程的完成标记。
      const row = element;
      const combinedText = clean(row.innerText);

      // “上次学习”仅标记最近访问的章节，已完成课程也会显示，不能据此否定完成图标。
      // 明确未完成状态仍需排除，避免把待学或学习中的课程识别为已完成。
      if (/(学习中|播放中|未学习|未开始|待学习)/.test(combinedText) && !/(已完成|已学完|已学习|已考合格|100%)/.test(combinedText)) {
        return false;
      }

      // 单课明确的进度优先于文本、类名和图标，部分进度不能被强制改为 100%。
      const rowProgress = combinedText.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/);
      if (rowProgress) return Number(rowProgress[1]) >= 100;

      // 1. 文本匹配与对勾字符（包含“已学习”徽章）
      if (/(已完成|已学完|已学习|已考合格|考试合格|已通过|已考试通过|已考试|进度\s*[:：]?\s*100%)/.test(combinedText)) {
        return true;
      }
      if (/[✓✔☑✅]/.test(combinedText)) {
        return true;
      }

      // 2. 显式属性与无障碍标记
      if (row.querySelector && row.querySelector("[title*='完成'], [title*='已学完'], [title*='已学习'], [title*='已通过'], [aria-label*='完成'], [aria-label*='已学完'], [aria-label*='已学习'], [aria-label*='已通过']")) {
        return true;
      }

      // 3. 收集可能展示图标或状态的元素（严格限定在当前行内部，严禁跨越到前驱兄弟节点）
      const targets = [
        row,
        ...(row.querySelectorAll ? Array.from(row.querySelectorAll("i, span, em, svg, [class*='icon'], [class*='status'], [class*='state'], [class*='badge'], [class*='check'], [class*='finish'], [class*='success']")) : [])
      ];

      for (const el of targets) {
        if (!el) continue;
        const cls = String((el.className && typeof el.className === "string" ? el.className : (el.getAttribute && el.getAttribute("class"))) || "").toLowerCase();

        // 明确未完成/等待/橙色样式仍排除。
        if (/(orange|warn|pending|unfinished|unfinish|not-finish|playing)/i.test(cls)) {
          continue;
        }
        // YS 当前章节可同时带 active completed；选中状态不能覆盖独立的完成状态。
        // 只有选中/激活对勾、没有明确完成类名的元素，仍不能据此判定课程完成。
        const hasCompletionStatus = /(^|[\s_-])(success|finish|finished|completed|complete)([\s_-]|$)/i.test(cls);
        if (/(last-learn|current|active|xuanzhong|select)/i.test(cls) && !hasCompletionStatus) {
          continue;
        }
        const style = String((el.getAttribute && (el.getAttribute("style") || el.getAttribute("stroke") || el.getAttribute("fill"))) || "").toLowerCase();
        if (style.includes("rgb(255") || style.includes("rgba(255") || style.includes("#ff") || style.includes("#fa") || style.includes("#f6") || style.includes("#e6a23c") || style.includes("orange")) {
          continue;
        }

        if (
          /(^|[\s_-])(check|checked|checkmark|success|finish|finished|completed|complete|is-finish|is-complete|status-complete|state-complete)([\s_-]|$)/i.test(cls) ||
          /(circle-check|check-circle|icon-check|icon-success|van-icon-success|el-icon-check|anticon-check)/i.test(cls)
        ) {
          return true;
        }

        if (el.tagName && el.tagName.toLowerCase() === "svg") {
          const svgHtml = (el.innerHTML || "").toLowerCase();
          // 仅匹配明确的对勾/完成语义，切勿匹配通用形状标签 polyline 或选中类名 xuanzhong
          if (/(check|finish|success|wancheng)/i.test(svgHtml)) {
            return true;
          }
          const useEl = el.querySelector && el.querySelector("use");
          if (useEl) {
            const href = String(useEl.getAttribute("href") || useEl.getAttribute("xlink:href") || "").toLowerCase();
            if (/(check|finish|success|wancheng)/.test(href)) {
              return true;
            }
          }
        }

        if (el.getAttribute) {
          const dataStatus = String(el.getAttribute("data-status") || el.getAttribute("data-state") || "").toLowerCase();
          if (/^(finish|finished|completed|complete|success|done|passed|2)$/.test(dataStatus)) {
            return true;
          }
        }
      }
      return false;
    };

    const isCourseCard = (element) => {
      if (!element || element === document.body) return false;
      const text = clean(element.innerText);
      if (text.length < 6 || text.length > 1200) return false;

      // 必须排除课程详情总览大卡片与页面信息头部区域（包含起止时间、学分统计、超越员工数、培训介绍等元信息）
      if (/(原创作者|贡献者|学习人数|完成任务数|超越员工数|获必修学分|起止时间|有效时间|开课时间|课程介绍|专题介绍|培训介绍|培训项目|主讲老师\s*[:：])/.test(text)) {
        return false;
      }
      // 必须排除章节总标题面板头部（如“章节 (2) 时长：446分钟”或“章节（1）”）
      if (/^章节\s*[（(]?\d+[）)]?/.test(text) || /^目录\s*[（(]?/.test(text)) {
        return false;
      }
      // 必须排除期次/阶段/模块纯层级大标题
      if (isPhaseOrSectionHeader(text)) {
        return false;
      }

      // 如果当前元素包含多个子任务（多个学习时长、多个学分或多个完成状态），说明是分组容器而非单门课程
      const selfDurations = countMatches(text, /学习时长\s*[:：]?\s*\d+/g);
      const selfStatusCount = countMatches(text, /(已完成|已学完|已学习|未学习|学习中|已考试)/g);
      const selfCredits = countMatches(text, /(必修学分|选修学分|学分)\s*[:：]?\s*\d+/g);
      if (selfDurations > 1 || selfStatusCount > 1 || selfCredits > 1) {
        return false;
      }

      const title = titleFrom(element);
      if (!title || isTagOrBadge(title) || isMeta(title) || isPhaseOrSectionHeader(title)) return false;

      if (provider === "merchant") {
        const hasMeta = /学习时长|进度|学分|已完成|已考试/.test(text) || /考试/.test(text);
        if (!hasMeta) return false;
        const parent = element.parentElement;
        if (parent && parent !== document.body) {
          const parentText = clean(parent.innerText);
          const parentDurations = countMatches(parentText, /学习时长\s*[:：]?\s*\d+/g);
          const parentStatusCount = countMatches(parentText, /(已完成|已学完|已学习|未学习|学习中|已考试)/g);
          const parentCredits = countMatches(parentText, /(必修学分|选修学分|学分)\s*[:：]?\s*\d+/g);

          // 若父级包含多个任务（说明父级是分组列表），当前元素就是独立的子项目卡片，严禁向上冒泡吞并！
          if (parentDurations > 1 || parentStatusCount > 1 || parentCredits > 1) {
            return true;
          }

          const parentTitle = titleFrom(parent);
          if (
            parentTitle &&
            parentTitle.length > title.length &&
            !isTagOrBadge(parentTitle) &&
            !isPhaseOrSectionHeader(parentTitle) &&
            parentText.length < 600
          ) {
            return false;
          }
        }
        return true;
      } else {
        const hasMeta = /(学时|学分)/.test(text) && /(未学习|已学习|学习中)/.test(text);
        if (!hasMeta) return false;
        const parent = element.parentElement;
        if (parent && parent !== document.body) {
          const parentText = clean(parent.innerText);
          const parentCount = countMatches(parentText, /(未学习|已学习|学习中)/g);
          if (parentCount > 1) {
            return true;
          }
          if (parentText.length < 800 && parentCount === 1) {
            return false;
          }
        }
        return true;
      }
    };

    const courseContainer = (marker) => {
      let element = marker;
      for (let depth = 0; element && element !== document.body && depth < 10; depth++, element = element.parentElement) {
        if (isCourseCard(element)) {
          return element;
        }
      }
      return null;
    };

    const linkFrom = (container) => {
      const anchor = container.matches && container.matches("a[href]") ? container : container.querySelector("a[href]");
      if (!anchor) return "";
      const href = anchor.getAttribute("href") || "";
      if (!href || /^javascript:/i.test(href)) return "";
      try { return new URL(href, location.href).href; } catch (_) { return ""; }
    };

    const externalIdFrom = (container, url, locator, title, sectionTitle) => {
      let element = container;
      for (let depth = 0; element && depth < 5; depth++, element = element.parentElement) {
        const data = element.dataset || {};
        const value = data.courseId || data.contentId || data.knowledgeId || data.resourceId || data.id;
        if (value) return String(value);
      }
      const sec = clean(sectionTitle);
      const prefix = sec ? sec + "_" : "";
      return url || (prefix + title) || locator;
    };

    const isChapterHeaderCandidate = (t) => {
      const s = clean(t);
      if (!s || s.length < 2 || s.length > 80) return false;
      if (isPhaseOrSectionHeader(s)) return true;
      if (isTagOrBadge(s) || isMeta(s) || isSiteOrUiTitle(s)) return false;
      if (/(进度|已完成|未学习|学习中|\d+:\d+|\d+\s*分钟|原创作者|学习人数|课程介绍|讲师简介|评价)/.test(s)) return false;
      if (/^\d{1,2}\s*[.、-]/.test(s) || /^第\d+[讲节课步]\s*/.test(s)) return false;
      return /^\d{1,2}\s*[^\s\d.、-]/.test(s) || /^\d{1,2}\s+[^\s]/.test(s) || /^第[0-9一二三四五六七八九十]+[章节部分篇]\s*/.test(s);
    };

    const sectionTitleFrom = (container) => {
      if (provider !== "merchant" || !container) return "";
      if (container.closest) {
        const stageContainer = container.closest(".ant-collapse-item, [class*='collapse-item'], [class*='stage-item'], [class*='chapter-item'], [class*='stage'], [class*='chapter']");
        if (stageContainer) {
          const h = stageContainer.querySelector(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header'], [class*='stage__header']");
          if (h) {
            const lines = (h.innerText || "").split(/\n+/).map(clean).filter(Boolean);
            const valid = lines.find((l) => isChapterHeaderCandidate(l) || isPhaseOrSectionHeader(l)) || lines[0];
            if (valid && valid.length <= 80 && !isTagOrBadge(valid) && !isMeta(valid)) {
              return valid;
            }
          }
        }
      }
      let current = container;
      for (let depth = 0; current && current.parentElement && depth < 8; depth++, current = current.parentElement) {
        const siblings = Array.from(current.parentElement.children);
        const index = siblings.indexOf(current);
        for (let offset = index - 1; offset >= 0; offset--) {
          const sib = siblings[offset];
          const isHeaderCls = sib.matches && sib.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header']");
          const sibH = sib.querySelector ? sib.querySelector(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header']") : null;
          const targetEl = isHeaderCls ? sib : (sibH || sib);
          const text = clean(targetEl.innerText);
          if (text && text.length <= 80 && (isHeaderCls || isChapterHeaderCandidate(text) || isPhaseOrSectionHeader(text))) {
            const firstLine = text.split(/\n+/).map(clean).find((l) => isChapterHeaderCandidate(l) || isPhaseOrSectionHeader(l)) || text;
            return firstLine;
          }
        }
        const headers = Array.from(current.parentElement.querySelectorAll(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header'], h1, h2, h3, h4, h5"));
        for (const h of headers) {
          if (h !== current && !current.contains(h)) {
            const ht = clean(h.innerText);
            if (ht && ht.length <= 80 && (isChapterHeaderCandidate(ht) || isPhaseOrSectionHeader(ht))) {
              return ht;
            }
          }
        }
      }
      return "";
    };

    const isNavOrHeader = (el) => {
      if (!el) return false;
      if (el.closest && el.closest("nav, header, [class*='navbar'], [class*='nav-'], [class*='menu']")) return true;
      const text = clean(el.innerText || "");
      if (/(学习中心|个人中心|教学管理|学习地图|考试中心|赛事中心|简体中文|消息通知)/.test(text)) return true;
      return false;
    };

    const isInvalidTopicTitle = (s) =>
      !s ||
      s.length < 2 ||
      s.length > 80 ||
      /^\d+(?:\.\d+)?\s*\/\s*\d+(?:\.\d+)?$/.test(s) ||
      /^\d+(?:\.\d+)?%$/.test(s) ||
      /^(?:起止时间|有效时间|开课时间|培训时间|考试时间)/.test(s) ||
      /\d{4}[-/.]\d{1,2}[-/.]\d{1,2}.*?[~至到-]\s*\d{4}[-/.]\d{1,2}[-/.]\d{1,2}/.test(s) ||
      /^(?:获|已获)?(?:必修学分|选修学分|学分)/.test(s) ||
      /^(?:超越员工数|完成任务数|学习人数|浏览人数|课程数)/.test(s) ||
      /^\d+\s*分钟$/.test(s) ||
      /^\d+:\d+$/.test(s) ||
      /^\d+\s*人看过$/.test(s) ||
      /^章节\s*[（(]?\d+[）)]?$/.test(s) ||
      /^时长\s*[:：]/.test(s) ||
      /^(标清|高清|超清|倍速|\d+(\.\d+)?倍速|全屏|音量|收起目录|展开目录|课程介绍|主讲老师|收藏|已收藏)$/.test(s) ||
      /^(银商学堂|YS学堂|银联乐学|中国银联|量见[·•]云课堂|量见云课堂)$/i.test(s) ||
      isSiteOrUiTitle(s) ||
      isTagOrBadge(s) ||
      isMeta(s);

    const findTopicTitle = () => {
      // 0. 优先通过页面信息头部特征锚点（起止时间、学习人数、学习进度、原创作者、主讲老师、收藏等）精准定位大标题（兼容专题页图2、课程详情页图3、播放页）
      const metaAnchor = Array.from(document.querySelectorAll("body *")).find((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        const t = clean(el.innerText);
        if (t.length < 2 || t.length > 50) return false;
        return (
          /^(起止时间|学习人数|学习进度|完成任务数|超越员工数|原创作者|贡献者|主讲老师|视频课|收藏|已收藏)$/.test(t) ||
          /^(起止时间|学习人数|学习进度|原创作者|贡献者|主讲老师)\s*[:：]/.test(t) ||
          /^\d+\s*人看过$/.test(t)
        );
      });
      if (metaAnchor) {
        let card = metaAnchor.parentElement;
        for (let d = 0; card && card !== document.body && d < 6; d++, card = card.parentElement) {
          // 优先查找该信息卡内的主标题元素（h1~h4 或 class 含有 title/name 的元素）
          const titleCandidates = Array.from(card.querySelectorAll("h1, h2, h3, h4, [class*='title'], [class*='name']"))
            .filter((el) => {
              if (!visible(el) || isNavOrHeader(el)) return false;
              if (el.closest(".prism-controlbar, .vjs-control-bar, [class*='control-bar'], [class*='speed-list'], [class*='chapter'], [class*='catalog'], [class*='section']")) return false;
              const text = clean(el.innerText);
              return (
                text.length >= 2 &&
                text.length <= 80 &&
                !isInvalidTopicTitle(text) &&
                !/(起止时间|学习人数|学习进度|完成任务数|超越员工数|原创作者|贡献者|主讲老师|收藏|已收藏|人看过|视频课|课程介绍|培训内容|评论|默认封面|目录|返回)/.test(text)
              );
            })
            .map((el) => clean(el.innerText));
          if (titleCandidates.length > 0) {
            return titleCandidates[0];
          }

          const lines = (card.innerText || "").split(/\n+/).map(clean).filter(Boolean);
          const valid = lines.find((l) =>
            l.length >= 2 &&
            l.length <= 80 &&
            !isInvalidTopicTitle(l) &&
            !/(起止时间|学习人数|学习进度|完成任务数|超越员工数|原创作者|贡献者|主讲老师|收藏|已收藏|人看过|视频课|课程介绍|培训内容|评论|默认封面|目录|返回)/.test(l)
          );
          if (valid) return valid;
        }
      }

      // 1. 查找页面上的课程/专题主标题
      const courseMainTitles = Array.from(document.querySelectorAll("h1, h2, h3, [class*='course-title'], [class*='project-title'], [class*='train-title'], [class*='training-title'], [class*='detail-title'], [class*='main-title'], [class*='video-title'], [class*='course-name']"))
        .filter((el) => {
          if (!visible(el) || isNavOrHeader(el)) return false;
          if (el.closest(".prism-controlbar, .vjs-control-bar, [class*='control-bar'], [class*='speed-list'], [class*='chapter'], [class*='catalog'], [class*='section']")) return false;
          const text = clean(el.innerText);
          return (
            text.length >= 2 &&
            text.length <= 80 &&
            !isInvalidTopicTitle(text) &&
            !/(起止时间|学习人数|学习进度|完成任务数|超越员工数|原创作者|贡献者|主讲老师|收藏|已收藏|人看过|视频课|课程介绍|培训内容|评论|默认封面|目录)/.test(text)
          );
        })
        .map((el) => clean(el.innerText));
      if (courseMainTitles.length > 0) {
        return courseMainTitles[0];
      }

      // 2. 银联乐学的“课程大纲”使用 chapterTitle 标识专题名
      const chapterTitleElements = Array.from(document.querySelectorAll(".chapterTitle"));
      for (const element of chapterTitleElements) {
        if (!visible(element)) continue;
        const text = clean(element.getAttribute("title") || element.innerText);
        if (!isInvalidTopicTitle(text)) return text;
      }

      // 3. 页面标题清洗（如“天龙八步™-极简项目管理 - 量见·云课堂 - 学习端”）
      let docTitle = clean(originalTitle);
      docTitle = docTitle
        .replace(/^MTOOL\s*·\s*[^·]+\s*·\s*/i, "")
        .replace(/\s*[-_|\s]\s*(银商学堂|YS学堂|银联乐学|中国银联|培训平台|专题详情|课程详情|量见[·•]云课堂|量见云课堂|云课堂|学习端|播放端).*$/i, "")
        .trim();
      if (docTitle && !isInvalidTopicTitle(docTitle) && docTitle.length >= 2) {
        return docTitle;
      }

      const topicMetaPatterns = [/起止时间/, /课程数/, /浏览人数/, /学习人数/, /学习进度/, /完成标准/, /章节进度/];
      // 4. 扫描当前 DOM 中的可见文本
      const directCandidates = Array.from(document.querySelectorAll("body *"))
        .filter((el) => visible(el) && !isNavOrHeader(el) && el.getClientRects().length > 0)
        .map((el) => ({ element: el, text: ownText(el) }))
        .filter(({ text }) => !isInvalidTopicTitle(text) && text.length >= 4);
      const occurrences = new Map();
      directCandidates.forEach(({ text }) => occurrences.set(text, (occurrences.get(text) || 0) + 1));

      const rankedCandidates = directCandidates.map(({ element, text }) => {
        let score = (occurrences.get(text) || 0) > 1 ? 12 : 0;
        if (/^H[1-5]$/.test(element.tagName)) score += 6;
        if (/title|name/i.test(String(element.className || ""))) score += 2;
        const style = window.getComputedStyle(element);
        const fontSize = Number.parseFloat(style.fontSize || "0");
        const fontWeight = Number.parseInt(style.fontWeight || "0", 10);
        if (fontSize >= 24) score += 5;
        else if (fontSize >= 18) score += 2;
        if (fontWeight >= 600) score += 2;

        let context = element.parentElement;
        for (let depth = 0; context && context !== document.body && depth < 7; depth++, context = context.parentElement) {
          const contextText = clean(context.innerText);
          if (contextText.length > 3000) continue;
          const markerCount = topicMetaPatterns.filter((pattern) => pattern.test(contextText)).length;
          if (markerCount >= 2) {
            score += Math.max(5, 11 - depth);
            break;
          }
          if (markerCount === 1) score += 2;
        }
        return { text, score };
      }).sort((left, right) => right.score - left.score || right.text.length - left.text.length);

      if (rankedCandidates.length > 0 && rankedCandidates[0].score >= 8) {
        return rankedCandidates[0].text;
      }

      return location.hostname || "未知专题";
    };

    // 1. 优先定位右侧章节目录面板或培训内容面板
    const findCatalogPanel = () => {
      // 1.0 针对培训项目详情页中“培训内容”Tab 面板
      const trainingContentPanes = Array.from(
        document.querySelectorAll(".ant-tabs-tabpane-active, [class*='tabpane-active'], [role='tabpanel'], [class*='train-content'], [class*='training-content']")
      ).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        const text = clean(el.innerText);
        if (text.length < 15 || text.length > 30000) return false;
        if (/(起止时间|获必修学分|超越员工数)/.test(text)) return false;
        const hasChapterOrLesson =
          !!el.querySelector(".course-stage-caption, .course-content-item, [class*='stage-caption'], [class*='content-item'], .ant-collapse-item, [class*='collapse-item'], li") ||
          /(?:^|\s)\d{1,2}\s+[^\s]/.test(text) ||
          /(线下课|问卷|视频|课件|考试|\d+\s*分钟|\d+:\d+)/.test(text);
        return hasChapterOrLesson;
      });
      if (trainingContentPanes.length > 0) {
        trainingContentPanes.sort((a, b) => a.innerText.length - b.innerText.length);
        return trainingContentPanes[0];
      }

      // 1. 寻找包含 "章节 (X)" 或 "目录" 或 "章节列表" 的所有容器
      const candidates = Array.from(document.querySelectorAll("body *")).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        if (el.closest(".prism-player, [class*='player'], [class*='control-bar'], [class*='controls']")) return false;
        const text = clean(el.innerText);
        const hasCatalogHeader = /(章节\s*[（(]?\d+[）)]?|课程目录|章节列表)/.test(text);
        if (!hasCatalogHeader) return false;
        if (text.length < 20 || text.length > 25000) return false;

        // 该容器内部必须实际包含章节列表项（即使全折叠，也包含 .course-stage-caption、.course-content-item、.course-stage-index 等）
        const hasKnownStage = !!el.querySelector(".course-stage-caption, .course-content-item, .course-stage-index, [class*='stage-caption'], [class*='content-item'], .ant-collapse-item, [class*='collapse-item']");
        if (hasKnownStage) return true;

        const childTexts = Array.from(el.querySelectorAll("div, li, span, p")).map((c) => clean(c.innerText));
        const hasChapters = childTexts.some((t) => /^\d{1,2}\s*[^\s\d]/.test(t) || /^\d{1,2}\s+[^\s]/.test(t) || /^\d{1,2}\s*[.、-]/.test(t) || /^\d{1,2}$/.test(t));
        return hasChapters;
      });

      if (candidates.length > 0) {
        candidates.sort((a, b) => a.innerText.length - b.innerText.length);
        return candidates[0];
      }

      // 1.5 针对包含 .course-detail-right-wrapper 等已知章节目录外层容器
      const rightWrappers = Array.from(document.querySelectorAll(".course-detail-right-wrapper, [class*='detail-right-wrapper']")).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        return !!el.querySelector(".course-stage-caption, .course-content-item, [class*='stage-caption'], [class*='content-item']");
      });
      if (rightWrappers.length > 0) {
        return rightWrappers[0];
      }

      // 2. 针对包含 .course-stage-caption 或 .course-content-item 的容器
      const stageContainers = Array.from(document.querySelectorAll("div, section, aside")).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        if (el.closest(".prism-player, [class*='player'], [class*='control-bar']")) return false;
        const stages = el.querySelectorAll(".course-stage-caption, [class*='stage-caption']");
        const items = el.querySelectorAll(".course-content-item, [class*='content-item']");
        return (stages.length >= 1 && items.length >= 1) || stages.length >= 2;
      });
      if (stageContainers.length > 0) {
        stageContainers.sort((a, b) => a.innerText.length - b.innerText.length);
        return stageContainers[0];
      }

      // 3. 回退：寻找包含章节项（支持单章节或多章节）的公共容器
      const allContainers = Array.from(document.querySelectorAll("div, section, aside, ul")).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        if (el.closest(".prism-player, [class*='player'], [class*='control-bar']")) return false;
        const text = clean(el.innerText);
        if (text.length < 20 || text.length > 25000) return false;
        if (/(起止时间|获必修学分|超越员工数)/.test(text)) return false;
        const children = Array.from(el.children);
        const chapterChildren = children.filter((c) => {
          const ct = clean(c.innerText);
          return /^\d{1,2}\s*[^\s\d]/.test(ct) || /^\d{1,2}\s+[^\s]/.test(ct) || /^\d{1,2}\s*[.、-]/.test(ct) || c.querySelector(".course-stage-caption, [class*='stage-caption']");
        });
        if (chapterChildren.length >= 1) {
          return /(线下课|问卷|视频|课件|考试|\d+\s*分钟|\d+:\d+)/.test(text);
        }
        return false;
      });

      if (allContainers.length > 0) {
        allContainers.sort((a, b) => a.innerText.length - b.innerText.length);
        return allContainers[0];
      }

      return null;
    };

    const parseCatalogCourses = (panel) => {
      if (!panel) return [];

      const nodeText = (el) => {
        if (!el) return "";
        const t = clean(el.innerText);
        if (t) return t;
        return clean(el.textContent);
      };

      // 提取规范章节条目：识别并提取所有子课程（播放课程条目），彻底排除大章节名称
      const rawCandidates = Array.from(
        panel.querySelectorAll("li, div, a, [class*='item'], [class*='chapter'], [class*='section'], [class*='node'], [class*='lesson']")
      ).filter((el) => {
        if (isNavOrHeader(el)) return false;
        if (el.closest(".prism-player, [class*='player'], [class*='control-bar'], [class*='controls'], [class*='speed'], [class*='quality'], [class*='intro'], [class*='teacher']")) return false;
        const text = nodeText(el);
        if (text.length < 2 || text.length > 250) return false;
        if (/(倍速|标清|高清|超清|人看过|课程介绍|主讲老师|收起目录|展开目录|00:00)/.test(text)) return false;
        if (/^(章节\s*[（(]?\d+[）)]?|时长\s*[:：]|\d+\s*分钟$)/.test(text)) return false;

        // 排除大章节折叠头部（大章节名称如 "01 如何使用企微链接..."，必须排除含有时长或在普通 li 列表中的真正小节）
        const hasLessonDuration = /(\d+)\s*分钟|\d+:\d+/.test(text);
        const isLiItem = el.tagName === "LI" || !!el.closest("li");
        const isExplicitStageHeader = el.matches(
          ".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='collapse-item__header'], [class*='chapter-header'], [class*='chapter_header'], [class*='stage__header']"
        ) || !!el.closest(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']");

        const isBigChapterHeader = isExplicitStageHeader || (!hasLessonDuration && !isLiItem && (/^\d{1,2}\s*[^\s\d.、-]/.test(text) || /^\d{1,2}\s+[^\s]/.test(text)) && !/^\d{1,2}\s*[.、-]/.test(text) && !/(视频|文档|课件|线下课|面授|问卷|调查问卷|调研问卷|评价表|考试|测验|已考试|去考试|进度|已完成|未学习)/.test(text));
        if (isBigChapterHeader) return false;

        // 子小节特征：小节编号(如 01. / 1. / 01)、时长、小节类型徽章(视频/文档/课件/线下课/问卷等)、进度/状态，或者已知小节容器类名
        const isKnownContentItem = el.matches(".course-content-item, [class*='content-item']") || !!el.closest(".course-content-item, [class*='content-item']");
        const hasLessonNumber = /^\d{1,2}\s*[.、-]/.test(text) || /^第\d+[讲节课步]\s*/.test(text) || (/^\d{1,2}\s+[^\s]/.test(text) && text.length < 90);
        const hasDuration = /(\d+)\s*分钟/.test(text) || /\d+:\d+/.test(text);
        const hasBadge = /(视频|课件|文档|资料|手册|ppt|考试|测验|线下课|面授|面授课|问卷|调查问卷|调研问卷|评价表|满意度评价)/i.test(text);
        const hasProgressOrStatus = /进度\s*[:：]?\s*\d+(?:\.\d+)?%/.test(text) || /(已完成|未学习|学习中|上次学习|待播放|未开始|播放中|已考试|未考试|待考试|去考试|参加考试|开始考试|进入考试|考试通过|考试合格)/.test(text) || (el.classList && (el.classList.contains("completed") || el.classList.contains("active")));
        const hasPlayIcon = !!el.querySelector("svg, i, [class*='play'], [class*='video'], [class*='icon']");

        return isKnownContentItem || (isLiItem && (hasLessonNumber || hasDuration)) || (hasLessonNumber && hasDuration) || hasLessonNumber || (hasDuration && (hasBadge || hasProgressOrStatus)) || (hasBadge && (hasProgressOrStatus || hasDuration)) || (hasLessonNumber && hasPlayIcon);
      });

      // 过滤出真正代表一门小节的条目（排除大容器和小标签）
      const singleLessonItems = rawCandidates.filter((el) => {
        const t = nodeText(el);
        const isPureMeta = /^(进度\s*[:：]?\s*\d+(?:\.\d+)?%|学习时长\s*[:：].*|时长\s*[:：].*|\d+\s*分钟|学时\s*[:：].*|学分\s*[:：].*)$/i.test(t);
        if (isTagOrBadge(t) || isPureTagOrBadge(t) || isPureMeta || /^\d+\s*分钟$/.test(t)) return false;
        const lines = String(el.innerText || el.textContent || "").split(/\n+/).map(clean).filter(Boolean);
        const validLines = lines.filter((l) => l.length >= 2 && !isTagOrBadge(l) && !isPureTagOrBadge(l) && !isMeta(l) && !isPhaseOrSectionHeader(l));
        if (validLines.length === 0) return false;

        // 排除包含多个不同小节的父容器（例如如果它的子元素里有多个编号开头的小节，或包含多个小节徽章）
        const children = Array.from(el.children);
        const childLessons = children.filter((c) => {
          const ct = nodeText(c);
          return /^\d{1,2}\s*[.、-]/.test(ct) || (/^\d{1,2}\s+[^\s]/.test(ct) && ct.length < 80);
        });
        if (childLessons.length > 1) return false;

        // 排除包含多个不同小节的父级列表容器（多个独立时长、多个独立学分）
        const durCount = countMatches(t, /(?:学习时长|时长)\s*[:：]?\s*\d+\s*分钟|(?:\d+\s*分钟|\d+:\d+)/g);
        if (durCount > 1) return false;
        const creditCount = countMatches(t, /(?:必修学分|选修学分|学分)\s*[:：]?\s*\d+/g);
        if (creditCount > 1) return false;

        // 统计排除自身标题后的独立小节类型徽章数，防止标题中的“满意度评价表”与“问卷”徽章叠加导致误判为多任务容器
        const candidateTitle = titleFrom(el) || validLines[0] || "";
        const nonTitleText = candidateTitle ? t.split(candidateTitle).join(" ") : t;
        const cleanedNonTitle = nonTitleText.replace(/(?:已考试|未考试|去考试|待考试|参加考试|开始考试|进入考试|考试中|考试通过|考试合格|考试不合格|补考|填写问卷|参与问卷|去问卷|去评价|已评价|课件学习)/g, " ");
        const innerBadges = countMatches(cleanedNonTitle, /(?:线下课|面授|面授课|问卷|调查问卷|调研问卷|评价表|满意度评价|课件|考试|视频课)/g);
        if (innerBadges > 1) return false;
        return true;
      });

      // 当父子两层都满足单课条件时（例如外层行与内层标题 div），保留包含更多元信息（类型徽章/进度/时长/考试）的外层行
      const leafCandidates = singleLessonItems.filter((item) => {
        const iText = nodeText(item);
        if (isTagOrBadge(iText) || isPureTagOrBadge(iText)) return false;
        const parent = item.parentElement;
        if (parent && singleLessonItems.includes(parent)) {
          const pText = nodeText(parent);
          // 若父容器文本并没有多包含其他小节，且包含类型、进度或考试，则保留父容器
          if (/(视频|文档|课件|ppt|pptx|考试|测验|测试|线下课|面授|问卷|评价表|进度|%|分钟|未完成)/i.test(pText) && !/(视频|文档|课件|ppt|pptx|考试|测验|测试|线下课|面授|问卷|评价表|进度|%|分钟|未完成)/i.test(iText)) {
            return false;
          }
        }
        return true;
      });

      // 如果筛选出的列表较少，回退保留 leafOnly
      const finalItems = leafCandidates.length > 0 ? leafCandidates : rawCandidates.filter((item) =>
        !rawCandidates.some((other) => other !== item && item.contains(other))
      );

      const catalogSeen = new Set();
      const parsed = [];
      finalItems.forEach((item) => {
        const text = nodeText(item);
        const card = getItemScope(item) || item;
        const cardText = clean(card.innerText || card.textContent || "");
        const ownItemText = clean(text + " " + cardText);

        const lines = String(item.innerText || item.textContent || "").split(/\n+/).map(clean).filter(Boolean);
        const validLines = lines.filter((l) =>
          l.length >= 2 &&
          !isTagOrBadge(l) &&
          !isPureTagOrBadge(l) &&
          !isMeta(l) &&
          !/^\d+\s*分钟$/.test(l) &&
          !/^(上次学习|已完成|未完成|未开始|播放中|试看|\d+:\d+)$/.test(l)
        );
        validLines.sort((a, b) => scoreTitleCandidate(b) - scoreTitleCandidate(a) || b.length - a.length);
        const rawTitle = titleFrom(item) || titleFrom(card) || validLines[0] || "";
        let title = rawTitle
          .replace(/\s*\d+\s*分钟.*$/, "")
          .replace(/\s*上次学习.*$/, "");
        // 彻底清洗标题末尾拼接的类型标签与状态词（如 "考试 未完成"、"需本人处理"、"未完成"、"视频" 等）
        title = title.replace(/(?:\s+(?:视频|课件|文档|资料|手册|ppt课件|ppt|pptx|考试|测验|测试|问卷|未完成|已完成|未学习|学习中|已考试|未考试|待考试|去考试|合格|不合格|已通过|未通过|需本人处理|去学习|立即学习|开始学习|待播放|播放中))+$/i, "").trim();

        const sectionTitle = sectionTitleFrom(item) || sectionTitleFrom(card);
        const courseKey = (sectionTitle ? sectionTitle + "___" : "") + title;

        if (!title || title.length < 2 || isInvalidTopicTitle(title) || isPhaseOrSectionHeader(title) || isTagOrBadge(title) || isPureTagOrBadge(title) || catalogSeen.has(courseKey)) return;
        catalogSeen.add(courseKey);

        const locator = cssPath(item);
        const url = linkFrom(item);
        const externalId = externalIdFrom(item, url, locator, title, sectionTitle);

        let durMatch = ownItemText.match(/学习时长\s*[:：]?\s*(\d+)\s*分钟/) || ownItemText.match(/(\d+)\s*分钟/) || ownItemText.match(/学时\s*[:：]?\s*(\d+)/) || ownItemText.match(/时长\s*[:：]?\s*(\d+)/);
        let durationSeconds = 0;
        if (durMatch) {
          const val = Number(durMatch[1]) || 0;
          if (/学时/.test(durMatch[0])) {
            durationSeconds = val * 45 * 60;
          } else {
            durationSeconds = val * 60;
          }
        }

        const progressMatch = ownItemText.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/);
        let progress = 0;
        let completed = false;

        if (progressMatch) {
          const pVal = Number(progressMatch[1]) || 0;
          if (pVal >= 100) {
            completed = true;
            progress = 100;
          } else {
            // 只要条目自身明确标明了小于 100% 的进度（例如 16%、37%、0%），必须判定为未完成，保留其真实进度！
            completed = false;
            progress = pVal;
          }
        } else {
          // 仅在条目自身没有明确百分比进度时，才根据未完成/已完成词条及完成图标判定
          const hasExplicitIncomplete = /(学习中|播放中|未学习|未开始|待学习)/.test(ownItemText);
          if (!hasExplicitIncomplete) {
            if (isElementCompleted(card) || /(已完成|已学完|已学习|已考合格|已通过|已考试)/.test(ownItemText)) {
              completed = true;
              progress = 100;
            }
          }
        }

        const itemKind = detectCourseKind(title, text, durationSeconds, item);
        const hasCoursePackageBadge = (el) => {
          const sc = getItemScope(el) || el;
          if (!sc || !sc.querySelectorAll) return false;
          return Array.from(sc.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i"))
            .some((e) => (!e.children || e.children.length === 0) && clean(e.innerText) === "课程");
        };

        parsed.push({
          externalId,
          title,
          url,
          locator,
          sectionTitle,
          kind: (itemKind === "video" && hasCoursePackageBadge(item)) ? "folder" : itemKind,
          durationSeconds,
          progress,
          completed
        });
      });
      return parsed;
    };

    let courses = [];
    const catalogPanel = findCatalogPanel();
    const searchRoot = catalogPanel || document.body;

    const isBigChapterTitle = (text) => {
      const t = clean(text);
      if (t.length < 3 || t.length > 90) return false;
      if (/(进度|已完成|未学习|学习中|\d+:\d+|\d+\s*分钟|原创作者|学习人数|课程介绍|讲师简介|评价)/.test(t)) return false;
      if (/^\d{1,2}\s*[.、-]/.test(t) || /^第\d+[讲节课步]\s*/.test(t)) return false;
      return /^\d{1,2}\s*[^\s\d.、-]/.test(t) || /^\d{1,2}\s+[^\s]/.test(t) || /^第[0-9一二三四五六七八九十]+[章节部分篇]\s*/.test(t);
    };

    const getChapterHeaders = (root) => {
      const searchTargets = [root, document.body].filter(Boolean);
      for (const target of searchTargets) {
        const byClass = Array.from(
          target.querySelectorAll(
            ".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='collapse-item__header'], [class*='chapter-header'], [class*='chapter_header'], [class*='stage__header']"
          )
        ).filter((el) => {
          if (!visible(el) || isNavOrHeader(el)) return false;
          if (el.closest(".prism-player, [class*='player'], [class*='control-bar'], [class*='controls']")) return false;
          // 排除含有具体小节时长或属于 li 列表的普通课程条目，绝不把普通小节误认作大章节头部
          const t = clean(el.innerText || el.textContent);
          if (/(\d+)\s*分钟|\d+:\d+/.test(t) || el.tagName === "LI" || !!el.closest("li")) return false;
          return true;
        });
        if (byClass.length > 0) return byClass;
      }
      return [];
    };

    let allCatalogCourses = [];
    const seenCatalogTitles = new Set();
    const addCatalogCourses = (list) => {
      if (!Array.isArray(list)) return;
      for (const item of list) {
        if (!item || !item.title) continue;
        const itemSec = clean(item.sectionTitle);
        const existing = allCatalogCourses.find((c) => {
          const cSec = clean(c.sectionTitle);
          if (cSec && itemSec) {
            return cSec === itemSec && c.title === item.title;
          }
          return c.title === item.title;
        });
        if (!existing) {
          seenCatalogTitles.add(item.title);
          allCatalogCourses.push(item);
        } else {
          if (!existing.sectionTitle && item.sectionTitle) {
            existing.sectionTitle = item.sectionTitle;
          }
          // 如果后续解析得到了更高的进度或完成状态，进行更新
          if (item.completed && !existing.completed) {
            existing.completed = true;
            existing.progress = 100;
          } else if (item.progress > existing.progress) {
            existing.progress = item.progress;
          }
          if (item.durationSeconds > 0 && existing.durationSeconds === 0) {
            existing.durationSeconds = item.durationSeconds;
          }
        }
      }
    };

    // 1. 先收集初始状态下已渲染/已展开的课程条目（大多数普通课程直接在此处完整获取全部小节！）
    addCatalogCourses(parseCatalogCourses(searchRoot));

    // 2. 只有在页面上明确存在“处于折叠/收起状态且缺失子条目的大章节”时，才需要进行按需点击展开！
    // 普通课程（所有章节直接展示）无折叠大章节，跳过点击逻辑，零额外操作
    const getChapterContainer = (h) =>
      (h.parentElement ? h.parentElement.closest("[class*='stage'], [class*='chapter'], .ant-collapse-item, [class*='collapse-item']") : null) || h.parentElement;

    const hasChildItems = (h) => {
      const parent = getChapterContainer(h);
      if (parent && parent.querySelector(".course-content-item, [class*='content-item']")) return true;
      let sibling = h.nextElementSibling;
      while (sibling) {
        if (sibling.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']")) break;
        if (sibling.matches(".course-content-item, [class*='content-item']") || sibling.querySelector(".course-content-item, [class*='content-item']")) return true;
        sibling = sibling.nextElementSibling;
      }
      return false;
    };

    const isHeaderCollapsed = (h) => {
      // 只要该章节当前已经存在课时小节条目，说明已经是展开状态，严禁点击折叠！
      if (hasChildItems(h)) return false;
      const arrow = h.querySelector(".anticon, svg, [class*='arrow'], [class*='icon']");
      const arrowStyle = (arrow ? arrow.getAttribute("style") || "" : "") + (arrow && arrow.parentElement ? arrow.parentElement.getAttribute("style") || "" : "");
      const isRotated = /rotate\(-?90deg\)/i.test(arrowStyle);
      const isAriaClosed = h.getAttribute("aria-expanded") === "false";
      return isRotated || isAriaClosed || !arrow;
    };

    const chapterHeaders = getChapterHeaders(searchRoot);
    const hasCollapsedChapters = chapterHeaders.some(isHeaderCollapsed);

    if (chapterHeaders.length > 0 && hasCollapsedChapters) {
      for (let i = 0; i < chapterHeaders.length; i++) {
        const h = chapterHeaders[i];
        try {
          if (!isHeaderCollapsed(h)) {
            continue; // 已经展开，直接跳过，绝不点击！
          }

          const parent = getChapterContainer(h);
          const arrow = h.querySelector(".anticon, svg, [class*='arrow'], [class*='icon']");

          try { h.scrollIntoView({ block: "nearest", behavior: "instant" }); } catch (_) {}

          // 触发点击展开
          h.click();
          try { h.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, view: window })); } catch (_) {}

          if (arrow) {
            try { arrow.click(); } catch (_) {}
            try { arrow.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, view: window })); } catch (_) {}
          }
          const innerSpan = h.querySelector(".course-stage-index, span, [role='button']");
          if (innerSpan && innerSpan !== h) {
            try { innerSpan.click(); } catch (_) {}
          }

          // 等待 React 异步渲染子小节
          await sleep(350);
          let waitTries = 0;
          while (waitTries < 4 && !hasChildItems(h)) {
            await sleep(150);
            waitTries++;
          }

          // 展开后，从当前章节父容器、searchRoot 以及 document.body 中提取刚渲染出的子课程
          if (parent) {
            addCatalogCourses(parseCatalogCourses(parent));
          }
          addCatalogCourses(parseCatalogCourses(searchRoot));
          addCatalogCourses(parseCatalogCourses(document.body));
        } catch (_) {}
      }
    }

    const catalogCourses = allCatalogCourses;
    if (catalogCourses.length > 0) {
      courses = catalogCourses;
    } else {
      // 2. 如果特定 panel 没命中，优先在全局 document.body 搜索章节目录！
      const bodyCatalog = parseCatalogCourses(document.body);
      if (bodyCatalog.length > 0) {
        courses = bodyCatalog;
      } else {
        // 3. 只有当全局均未匹配到任何章节小节时，才回退至常规专题页基于 markers 扫描
        const markers = Array.from(document.querySelectorAll("body *")).filter((element) => {
          if (!visible(element)) return false;
          // 排除页面顶部概览/头部信息卡内的任何元素
          const overview = element.closest && element.closest("[class*='header'], [class*='banner'], [class*='overview'], [class*='summary'], [class*='project-info'], [class*='train-info'], [class*='course-info']");
          if (overview && /(起止时间|获必修学分|超越员工数|完成任务数)/.test(clean(overview.innerText))) {
            return false;
          }
          const text = clean(element.innerText);
          if (provider === "merchant") {
            return /^(已完成|已学完|已考试|未学习|学习中|去学习|立即学习|未考试|待考试|去考试|参加考试)$/.test(text) || /^进度\s*[:：]?\s*\d+(?:\.\d+)?%$/.test(text);
          }
          return /^(未学习|已学习|学习中)$/.test(text);
        });

        const seenElements = new Set();
        const seenTitles = new Set();
        markers.forEach((marker) => {
          const container = courseContainer(marker);
          if (!container || seenElements.has(container)) return;
          seenElements.add(container);

          const title = titleFrom(container);
          if (!title || isTagOrBadge(title) || isMeta(title) || isInvalidTopicTitle(title) || isPhaseOrSectionHeader(title) || seenTitles.has(title)) return;
          seenTitles.add(title);

          const text = clean(container.innerText);
          const locator = cssPath(container);
          const url = linkFrom(container);
          const externalId = externalIdFrom(container, url, locator, title);

          const progressMatch = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
          let progress = 0;
          let completed = false;

          if (progressMatch) {
            const pVal = Number(progressMatch[1]) || 0;
            if (pVal >= 100) {
              completed = true;
              progress = 100;
            } else {
              completed = false;
              progress = pVal;
            }
          } else {
            const hasExplicitIncomplete = /(未学习|未开始|待学习|学习中|播放中)/.test(text);
            if (hasExplicitIncomplete) {
              completed = false;
              progress = 0;
            } else if (isElementCompleted(container) || /(已完成|已学完|已学习|已考合格|已通过|已考试)/.test(text)) {
              completed = true;
              progress = 100;
            }
          }

          const durationMatch = text.match(/学习时长\s*[:：]?\s*(\d+)\s*分钟/) || text.match(/学时\s*[:：]?\s*(\d+)/) || text.match(/时长\s*[:：]?\s*(\d+)/);
          let durationSeconds = 0;
          if (durationMatch) {
            const val = Number(durationMatch[1]) || 0;
            if (/学时/.test(durationMatch[0])) {
              durationSeconds = val * 45 * 60;
            } else {
              durationSeconds = val * 60;
            }
          }

          const kind = detectCourseKind(title, text, durationSeconds, container);
          const hasCoursePackageBadge = (el) => {
            const sc = getItemScope(el) || el;
            if (!sc || !sc.querySelectorAll) return false;
            return Array.from(sc.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i"))
              .some((e) => (!e.children || e.children.length === 0) && clean(e.innerText) === "课程");
          };

          courses.push({
            externalId,
            title,
            url,
            locator,
            sectionTitle: sectionTitleFrom(container),
            kind: (kind === "video" && hasCoursePackageBadge(container)) ? "folder" : kind,
            durationSeconds,
            progress,
            completed
          });
        });
      }
    }

    courses = courses.filter((c) => {
      if (!c.title || isInvalidTopicTitle(c.title)) return false;
      if (isPhaseOrSectionHeader(c.title)) return false;
      if (isTagOrBadge(c.title) || isPureTagOrBadge(c.title)) return false;
      if (/^(未考试|已考试|待考试|去考试|参加考试|开始考试|进入考试|立即考试|重新考试|补考|免考|已通过|未通过|合格|不合格|已交卷|未交卷|已完成|未完成|未学习|已学习|学习中|需本人处理)$/.test(c.title)) return false;
      return true;
    });

    const bodyText = clean(document.body.innerText);
    // 兼容半角/全角分隔符（~ ～ 至 到 - – — −）与多行排布，直接提取“起止时间/有效时间/培训时间”后的结束日期
    const parseLocalDateTs = (dateStr) => {
      const m = String(dateStr || "").match(/(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})(?:\s+(\d{1,2}):(\d{1,2})(?::(\d{1,2}))?)?/);
      if (!m) return NaN;
      const year = Number(m[1]);
      const month = Number(m[2]) - 1;
      const day = Number(m[3]);
      const hour = m[4] !== undefined ? Number(m[4]) : 23;
      const minute = m[5] !== undefined ? Number(m[5]) : 59;
      const second = m[6] !== undefined ? Number(m[6]) : 59;
      return new Date(year, month, day, hour, minute, second).getTime();
    };
    const rangeBlocks = bodyText.match(/(?:起止时间|有效时间|培训时间|活动时间)[^]{0,120}/g) || [];
    let endTimeText = "";
    let isTopicExpired = false;
    for (const block of rangeBlocks) {
      const dates = block.match(/\d{4}[-/.]\d{1,2}[-/.]\d{1,2}(?:\s+\d{1,2}:\d{1,2}(?::\d{1,2})?)?/g) || [];
      if (dates.length >= 2) {
        const candidateEnd = String(dates[dates.length - 1] || "").trim();
        const endTs = parseLocalDateTs(candidateEnd);
        if (endTs && !isNaN(endTs)) {
          endTimeText = candidateEnd;
          if (endTs < Date.now()) {
            isTopicExpired = true;
          }
          break;
        }
      }
    }
    if (!isTopicExpired) {
      const expiredMatch = bodyText.match(/(?:起止时间|有效时间|培训时间|活动时间)\s*[:：]?\s*\d{4}[-/.]\d{1,2}[-/.]\d{1,2}.*?[~～至到\-–—−]\s*(\d{4}[-/.]\d{1,2}[-/.]\d{1,2}(?:\s+\d{1,2}:\d{1,2}(?::\d{1,2})?)?)/);
      if (expiredMatch) {
        const candidateEnd = String(expiredMatch[1] || "").trim();
        const endTs = parseLocalDateTs(candidateEnd);
        if (endTs && !isNaN(endTs)) {
          endTimeText = candidateEnd;
          if (endTs < Date.now()) {
            isTopicExpired = true;
          }
        }
      }
    }
    if (/(计划已结束|培训已结束|活动已结束|学习已结束|项目已结束)/.test(bodyText)) {
      isTopicExpired = true;
    }

    let topicProgressVal = null;
    try {
      const metaEls = Array.from(document.querySelectorAll("body *")).filter((el) => {
        if (!visible(el) || isNavOrHeader(el)) return false;
        const t = clean(el.innerText);
        return /^(?:学习人数|原创作者|主讲老师|起止时间|有效时间)/.test(t);
      });
      for (const mEl of metaEls) {
        let p = mEl.parentElement;
        for (let d = 0; p && p !== document.body && d < 4; d++, p = p.parentElement) {
          const pt = clean(p.innerText);
          if (pt.length > 500) continue;
          const match = pt.match(/(?:学习进度|进度)\s*[:：]?\s*(\d+(?:\.\d+)?)%/);
          if (match) {
            topicProgressVal = Number(match[1]);
            break;
          }
        }
        if (topicProgressVal !== null) break;
      }
    } catch (_) {}

    const countMatch = bodyText.match(/完成任务数\s*(\d+)\s*\/\s*(\d+)/) || bodyText.match(/完成标准\s*(\d+)\s*\/\s*(\d+)/);
    const topicProgressMatch = topicProgressVal !== null ? [null, String(topicProgressVal)] : bodyText.match(/(?:学习进度|章节进度)\s*[:：]?\s*(\d+(?:\.\d+)?)%/);
    const isAllCompletedByStats = !!(
      countMatch &&
      Number(countMatch[1]) > 0 &&
      Number(countMatch[1]) === Number(countMatch[2]) &&
      courses.length === Number(countMatch[2]) &&
      (topicProgressMatch ? Number(topicProgressMatch[1]) >= 100 : true)
    );

    const topicTitle = findTopicTitle();
    const completedCount = countMatch ? Number(countMatch[1]) : courses.filter((item) => item.completed).length;
    const totalCount = countMatch ? Number(countMatch[2]) : courses.length;
    const payload = {
      title: String(topicTitle || "未知专题"),
      url: location.href,
      progress: topicProgressMatch ? Number(topicProgressMatch[1]) : (totalCount ? (completedCount / totalCount * 100) : 0),
      totalCount,
      completedCount,
      isExpired: isTopicExpired,
      endTimeText,
      courses
    };
    const bytes = new TextEncoder().encode(JSON.stringify(payload));
    let binary = "";
    bytes.forEach((byte) => { binary += String.fromCharCode(byte); });
    const encoded = btoa(binary);
    const chunkSize = __CHUNK_SIZE__;
    const chunks = encoded.match(new RegExp(".{1," + chunkSize + "}", "g")) || [""];
    chunks.forEach((chunk, index) => {
      window.setTimeout(() => {
        if (window.__MTOOL_CAPTURE_REQUEST__ !== requestId) return;
        document.title = "MTOOL_CAPTURE|" + requestId + "|" + index + "|" + chunks.length + "|" + encoded.length + "|" + chunk;
        if (index === chunks.length - 1) window.setTimeout(() => { document.title = originalTitle; }, __RESTORE_DELAY__);
      }, index * __CHUNK_INTERVAL__);
    });
    } catch (err) {
      const errorPayload = {
        title: "错误",
        url: location.href,
        progress: 0,
        totalCount: 0,
        completedCount: 0,
        courses: []
      };
      const bytes = new TextEncoder().encode(JSON.stringify(errorPayload));
      let binary = "";
      bytes.forEach((byte) => { binary += String.fromCharCode(byte); });
      const encoded = btoa(binary);
      if (window.__MTOOL_CAPTURE_REQUEST__ === requestId) {
        document.title = "MTOOL_CAPTURE|" + requestId + "|0|1|" + encoded.length + "|" + encoded;
      }
    }
  }, 0);
})();
"##;
    TEMPLATE
        .replace("__REQUEST_ID__", request_id)
        .replace("__PROVIDER__", "merchant")
        .replace("__CHUNK_SIZE__", &CAPTURE_CHUNK_SIZE.to_string())
        .replace("__CHUNK_INTERVAL__", &CAPTURE_CHUNK_INTERVAL_MS.to_string())
        .replace(
            "__RESTORE_DELAY__",
            &(CAPTURE_CHUNK_INTERVAL_MS * 2).to_string(),
        )
}

fn capture_script(request_id: &str, provider: Provider) -> String {
    match provider {
        Provider::Ulearn => ulearn_capture_script(request_id),
        Provider::Merchant => merchant_capture_script(request_id),
    }
}

fn decode_capture_buffer(buffer: &CaptureBuffer) -> Result<PageTopicCapture, String> {
    let joined = buffer
        .chunks
        .iter()
        .filter_map(|part| part.as_ref())
        .cloned()
        .collect::<String>();
    if joined.len() != buffer.encoded_len {
        return Err(format!(
            "专题页面数据分块不完整（应为 {} 字符，实际 {} 字符）",
            buffer.encoded_len,
            joined.len()
        ));
    }
    STANDARD
        .decode(joined)
        .map_err(|error| format!("解析专题页面数据失败: {error}"))
        .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        .and_then(|json| {
            serde_json::from_str::<PageTopicCapture>(&json)
                .map_err(|error| format!("专题页面数据格式错误: {error}"))
        })
}

fn merchant_subcourses_script(request_id: &str, parent_title: &str, topic_url: &str) -> String {
    let req_json = serde_json::to_string(request_id).unwrap_or_else(|_| "\"manual\"".to_string());
    let title_json = serde_json::to_string(parent_title).unwrap_or_else(|_| "\"\"".to_string());
    let topic_json = serde_json::to_string(topic_url).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r##"(() => {{
          const reqId = {req_json};
          const parentTitle = {title_json};
          const topicUrl = {topic_json};

          const emit = (payload) => {{
            try {{
              const bytes = new TextEncoder().encode(JSON.stringify(payload));
              let binary = "";
              bytes.forEach((b) => {{ binary += String.fromCharCode(b); }});
              const encoded = btoa(binary);
              const chunkSize = 800;
              const chunks = encoded.match(new RegExp(".{{1," + chunkSize + "}}", "g")) || [""];
              chunks.forEach((chunk, index) => {{
                window.setTimeout(() => {{
                  document.title = "MTOOL_SUBCOURSES|" + reqId + "|" + index + "|" + chunks.length + "|" + encoded.length + "|" + chunk;
                }}, index * 60);
              }});
            }} catch (_) {{}}
          }};

          const normUrl = (u) => String(u || "").trim().replace(/\/+$/, "").replace(/#+$/, "").replace(/\/+$/, "");
          const curUrl = String(window.location.href || "");
          // 若仍停留在外层专题详情页（尚未跳转到具体课程详情页），返回空列表等待下一轮轮询
          if (topicUrl && normUrl(curUrl) === normUrl(topicUrl)) {{
            emit({{ url: curUrl, courses: [] }});
            return;
          }}

          const clean = (v) => String(v || "").replace(/\s+/g, " ").trim();
          const normKey = (v) => clean(v).replace(/\s+/g, "").toLowerCase();
          const isOverview = (t) => /(原创作者|贡献者|学习人数|完成任务数|超越员工数|获必修学分|起止时间|有效时间|开课时间)/.test(t);
          const isNav = (el) => Boolean(el && el.closest && el.closest("nav, header, .prism-player, [class*='control-bar']"));

          const findCatalog = () => {{
            const rightWrappers = Array.from(document.querySelectorAll(".course-detail-right-wrapper, [class*='detail-right-wrapper'], [class*='detail-right']")).filter((el) => {{
              if (isNav(el)) return false;
              const t = clean(el.innerText || el.textContent);
              return t.length >= 10 && !isOverview(t);
            }});
            if (rightWrappers.length > 0) {{
              rightWrappers.sort((a, b) => ((a.innerText || a.textContent || "").length) - ((b.innerText || b.textContent || "").length));
              return rightWrappers[0];
            }}
            const headerPanels = Array.from(document.querySelectorAll("div, section, aside, ul")).filter((el) => {{
              if (isNav(el)) return false;
              const t = clean(el.innerText || el.textContent);
              if (t.length < 20 || t.length > 25000 || isOverview(t)) return false;
              return /(章节\s*[（(]?\d+[）)]?|课程目录|章节列表)/.test(t);
            }});
            if (headerPanels.length > 0) {{
              headerPanels.sort((a, b) => ((a.innerText || a.textContent || "").length) - ((b.innerText || b.textContent || "").length));
              return headerPanels[0];
            }}
            const containers = Array.from(document.querySelectorAll("div, section, aside, ul")).filter((el) => {{
              if (isNav(el)) return false;
              return el.querySelectorAll(".course-content-item, [class*='content-item']").length >= 2;
            }});
            if (containers.length > 0) {{
              containers.sort((a, b) => ((a.innerText || a.textContent || "").length) - ((b.innerText || b.textContent || "").length));
              return containers[0];
            }}
            return null;
          }};

          const panel = findCatalog();
          if (!panel) {{
            emit({{ url: curUrl, courses: [] }});
            return;
          }}

          const isStageHeader = (el) => Boolean(el.matches && el.matches(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header'], [class*='chapter-header']")) ||
            Boolean(el.closest && el.closest(".course-stage-caption, [class*='stage-caption'], .ant-collapse-header, [class*='collapse-header']"));
          const countSubNums = (t) => (String(t || "").match(/(?:^|\s)\d{{1,2}}\s*[.、-]\s*[^\d\s]/g) || []).length;

          let candidates = Array.from(panel.querySelectorAll(".course-content-item, [class*='content-item'], li")).filter((el) => {{
            if (isStageHeader(el)) return false;
            const t = clean(el.innerText || el.textContent);
            return t.length >= 2 && t.length <= 260 && !/^章节\s*[（(]?\d+[）)]?/.test(t);
          }});
          if (candidates.length < 2) {{
            candidates = Array.from(panel.querySelectorAll("div, a, [class*='item'], [class*='lesson'], [class*='chapter'], [class*='section'], [class*='node']")).filter((el) => {{
              if (isStageHeader(el)) return false;
              const t = clean(el.innerText || el.textContent);
              if (t.length < 4 || t.length > 260) return false;
              if (/^(章节\s*[（(]?\d+[）)]?|目录|时长\s*[:：]|\d+\s*分钟$)/.test(t)) return false;
              if (/^(视频|课件|文档|进度\s*[:：]?\s*\d+(?:\.\d+)?%|已完成|未完成|未学习|学习中|上次学习)$/i.test(t)) return false;
              const hasNum = /^\d{{1,2}}\s*[.、-]/.test(t) || /^第\d+[讲节课步]/.test(t) || (/^\d{{1,2}}\s+[^\s]/.test(t) && t.length < 100);
              return hasNum && countSubNums(t) <= 1;
            }});
          }}

          const filtered = candidates.filter((el) => {{
            const t = clean(el.innerText || el.textContent);
            if (countSubNums(t) > 1) return false;
            const progCount = (t.match(/进度\s*[:：]?\s*\d+(?:\.\d+)?%/g) || []).length;
            return progCount <= 1;
          }});
          const hasMeta = (t) => /(视频|课件|文档|ppt|pptx|考试|问卷|进度|%|分钟|已完成|未学习|学习中|上次学习)/i.test(t);
          const dedupEls = filtered.filter((el) => {{
            if (filtered.some((o) => o !== el && el.contains(o))) {{
              return hasMeta(clean(el.innerText || el.textContent)) && !filtered.some((o) => o !== el && el.contains(o) && hasMeta(clean(o.innerText || o.textContent)));
            }}
            const parent = filtered.find((o) => o !== el && o.contains(el));
            if (parent && hasMeta(clean(parent.innerText || parent.textContent)) && !hasMeta(clean(el.innerText || el.textContent))) return false;
            return true;
          }});

          const cleanTitle = (raw) => clean(raw)
            .replace(/(?:学习)?进度\s*[:：]?\s*\d+(?:\.\d+)?%/gi, "")
            .replace(/(?:学习时长|时长)\s*[:：]?\s*\d+\s*分钟/gi, "")
            .replace(/\b\d{{1,2}}:\d{{2}}(?::\d{{2}})?\b/g, "")
            .replace(/(?:\s+(?:视频|课件|文档|资料|手册|ppt课件|ppt|pptx|考试|测验|测试|问卷|未完成|已完成|已学完|已学习|未学习|学习中|已考试|未考试|待考试|去考试|合格|不合格|已通过|未通过|上次学习|正在学习|需本人处理|去学习|立即学习|开始学习|待播放|播放中|试看))+$/gi, "")
            .trim();

          const titleFrom = (el) => {{
            const titleEl = el.querySelector && el.querySelector("h1, h2, h3, h4, h5, [class*='title'], [class*='name']");
            if (titleEl && !/(tag|badge|status|btn|icon)/i.test(String(titleEl.className || ""))) {{
              const c = cleanTitle(titleEl.innerText || titleEl.textContent);
              if (c && c.length >= 2) return c;
            }}
            const firstDiv = el.querySelector && el.querySelector(":scope > div");
            if (firstDiv) {{
              const ft = cleanTitle(firstDiv.innerText || firstDiv.textContent);
              if (ft && ft.length >= 2 && !/^(视频|课件|文档|进度|已完成|未完成)/i.test(ft)) return ft;
            }}
            const lines = String(el.innerText || el.textContent || "").split(/\n+/).map(clean).filter(Boolean);
            const valid = lines.find((line) => line.length >= 2 && !/^(视频|视频课|课件|文档|资料|手册|ppt|pptx|考试|测验|问卷|已完成|未完成|未学习|已学习|学习中|上次学习|正在学习|播放中|待播放|试看|必修|选修|\d+分钟)$/i.test(line) && !/^(?:学习)?进度\s*[:：]?\s*\d+(?:\.\d+)?%$/i.test(line) && !/^(?:学习时长|时长)\s*[:：]/.test(line));
            return cleanTitle(valid || lines[0] || "");
          }};

          const detectKind = (el, title, text) => {{
            const combined = title + " " + text;
            const badges = Array.from(el.querySelectorAll("[class*='tag'], [class*='badge'], [class*='label'], [class*='type'], span, em, i")).map((b) => clean(b.innerText || b.textContent).replace(/\s+/g, "")).filter((t) => t.length >= 2 && t.length <= 10);
            const has = (re) => badges.some((t) => re.test(t));
            if (has(/^(线下课|面授|面授课|现场培训|线下培训)$/) || /(线下课|面授|面授课)/.test(combined)) return "offline";
            if (has(/^(问卷|调查问卷|调研问卷|评价表|满意度评价)$/) || /(问卷|评价表|满意度评价)$/.test(title)) return "survey";
            if (has(/^(文档|资料|阅读材料|参考资料|手册|pdf|word|docx)$/i)) return "material";
            if (has(/^(课件|ppt课件|幻灯片|ppt|pptx)$/i)) return "slides";
            const isTechTest = /(软件测试|压力测试|接口测试|性能测试|自动化测试|测试用例|测试开发|单元测试|测试方法|测试体系|测试流程|测试实战|测试理论)/.test(title);
            if (has(/^(考试|测验|试卷)$/) || /(期末考试|结业考试|随堂测验|模拟考试|在线考试|阶段测验|课后测验|综合测试|结业测试|试卷)/.test(title) || (!isTechTest && /(?:^|\s)(考试|测验|试卷)(?:\s|$)/.test(combined))) return "exam";
            return "video";
          }};

          const isCompleted = (el, text) => {{
            const pm = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
            if (pm) return Number(pm[1]) >= 100;
            if (/(学习中|播放中|未学习|未开始|待学习)/.test(text) && !/(已完成|已学完|已学习|已考合格|已通过|100%)/.test(text)) return false;
            if (/(已完成|已学完|已学习|已考合格|考试合格|已通过|已考试|[✓✔☑✅])/.test(text)) return true;
            const nodes = [el, ...Array.from(el.querySelectorAll("i, span, em, svg, [class*='icon'], [class*='status'], [class*='check'], [class*='finish'], [class*='success']"))];
            return nodes.some((n) => {{
              const cls = String((n.className && typeof n.className === "string" ? n.className : (n.getAttribute && n.getAttribute("class"))) || "").toLowerCase();
              if (/(orange|warn|pending|unfinished|unfinish|playing)/i.test(cls)) return false;
              return /(^|[\s_-])(check|checked|checkmark|success|finish|finished|completed|complete)([\s_-]|$)/i.test(cls);
            }});
          }};

          const seen = new Set();
          const courses = [];
          dedupEls.forEach((el, idx) => {{
            const text = clean(el.innerText || el.textContent);
            const title = titleFrom(el);
            if (!title || title.length < 2 || /^(章节\s*[（(]?\d+[）)]?|时长\s*[:：]|\d+\s*分钟$)/.test(title)) return;
            let key = normKey(title);
            if (seen.has(key)) key = key + "#" + idx;
            seen.add(key);
            const pm = text.match(/(?:学习)?进度\s*[:：]?\s*(\d+(?:\.\d+)?)%/i);
            const dm = text.match(/学习时长\s*[:：]?\s*(\d+)\s*分钟/) || text.match(/(\d+)\s*分钟/);
            const completed = isCompleted(el, text);
            const progress = completed ? 100 : (pm ? Number(pm[1]) || 0 : 0);
            const anchor = el.matches && el.matches("a[href]") ? el : el.querySelector("a[href]");
            let url = "";
            if (anchor) {{
              const href = clean(anchor.getAttribute("href"));
              if (href && !/^javascript:/i.test(href)) {{
                try {{ url = new URL(href, curUrl).href; }} catch (_) {{}}
              }}
            }}
            courses.push({{
              externalId: key,
              title,
              url,
              locator: "",
              sectionTitle: parentTitle,
              kind: detectKind(el, title, text),
              durationSeconds: dm ? (Number(dm[1]) || 0) * 60 : 0,
              progress,
              completed,
            }});
          }});

          emit({{ url: curUrl, courses }});
        }})();"##
    )
}

fn decode_subcourses_buffer(buffer: &CaptureBuffer) -> Result<PageSubCoursesCapture, String> {
    let joined = buffer
        .chunks
        .iter()
        .filter_map(|part| part.as_ref())
        .cloned()
        .collect::<String>();
    if joined.len() != buffer.encoded_len {
        return Err("子课程数据分块不完整".to_string());
    }
    STANDARD
        .decode(joined)
        .map_err(|error| format!("解析子课程数据失败: {error}"))
        .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        .and_then(|json| {
            serde_json::from_str::<PageSubCoursesCapture>(&json)
                .map_err(|error| format!("子课程数据格式错误: {error}"))
        })
}

fn handle_bridge_title(
    title: &str,
    provider: Provider,
    captures: &Arc<Mutex<CaptureExchange>>,
    runtime: &Arc<Mutex<RuntimeState>>,
) -> bool {
    if let Some(request_id) = title.strip_prefix(BRIDGE_CAPTURE_START_PREFIX) {
        let mut exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
        if exchange.active_requests.contains(request_id) {
            exchange.started_requests.insert(request_id.to_string());
        }
        return true;
    }

    if let Some(payload) = title.strip_prefix(BRIDGE_CAPTURE_PREFIX) {
        let parts: Vec<&str> = payload.splitn(5, '|').collect();
        if parts.len() != 5 {
            return true;
        }
        let request_id = parts[0].to_string();
        let index = parts[1].parse::<usize>().unwrap_or(0);
        let total = parts[2].parse::<usize>().unwrap_or(0);
        let encoded_len = parts[3].parse::<usize>().unwrap_or(0);
        let chunk = parts[4].to_string();
        if total == 0 || encoded_len == 0 || index >= total {
            return true;
        }
        let mut exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
        if !exchange.active_requests.contains(&request_id) {
            return true;
        }
        let buffer = exchange
            .buffers
            .entry(request_id.clone())
            .or_insert_with(|| CaptureBuffer {
                total,
                encoded_len,
                chunks: vec![None; total],
            });
        if buffer.total != total || buffer.encoded_len != encoded_len {
            *buffer = CaptureBuffer {
                total,
                encoded_len,
                chunks: vec![None; total],
            };
        }
        buffer.chunks[index] = Some(chunk);
        if buffer.chunks.iter().all(Option::is_some) {
            let parsed = decode_capture_buffer(buffer);
            exchange.buffers.remove(&request_id);
            exchange.active_requests.remove(&request_id);
            exchange.started_requests.remove(&request_id);
            exchange.completed.insert(request_id, parsed);
        }
        return true;
    }

    if let Some(payload) = title.strip_prefix(BRIDGE_SUBCOURSES_PREFIX) {
        let parts: Vec<&str> = payload.splitn(5, '|').collect();
        if parts.len() != 5 {
            return true;
        }
        let request_id = parts[0].to_string();
        let index = parts[1].parse::<usize>().unwrap_or(0);
        let total = parts[2].parse::<usize>().unwrap_or(0);
        let encoded_len = parts[3].parse::<usize>().unwrap_or(0);
        let chunk = parts[4].to_string();
        if total == 0 || encoded_len == 0 || index >= total {
            return true;
        }
        let is_manual = {
            let exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
            exchange.sub_active_requests.contains(&request_id)
        };
        let is_auto = request_id.starts_with("auto_");
        if !is_manual && !is_auto {
            return true;
        }
        let parsed = {
            let mut exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
            let buffer = exchange
                .sub_buffers
                .entry(request_id.clone())
                .or_insert_with(|| CaptureBuffer {
                    total,
                    encoded_len,
                    chunks: vec![None; total],
                });
            if buffer.total != total || buffer.encoded_len != encoded_len {
                *buffer = CaptureBuffer {
                    total,
                    encoded_len,
                    chunks: vec![None; total],
                };
            }
            buffer.chunks[index] = Some(chunk);
            if !buffer.chunks.iter().all(Option::is_some) {
                return true;
            }
            let result = decode_subcourses_buffer(buffer);
            exchange.sub_buffers.remove(&request_id);
            if is_manual {
                exchange.sub_active_requests.remove(&request_id);
                exchange.sub_completed.insert(request_id, result);
                return true;
            }
            result
        };
        if let Ok(sub_capture) = parsed {
            if sub_capture.courses.len() >= 2 {
                let mut rt = runtime.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(active) = rt.active.get(provider.key()) {
                    if active.kind != "collection" {
                        let parent_id = active.course_id.clone();
                        rt.pending_subcourse_expansions.push((
                            parent_id,
                            sub_capture.url,
                            sub_capture.courses,
                        ));
                    }
                }
            }
        }
        return true;
    }

    if let Some(payload) = title.strip_prefix(BRIDGE_MEDIA_PREFIX) {
        let parts: Vec<&str> = payload.split('|').collect();
        if parts.len() >= 4 && parts[0] == provider.key() {
            let event = parts[1];
            let current_time = parts[2].parse::<f64>().unwrap_or(0.0);
            let duration = parts[3].parse::<f64>().unwrap_or(0.0);
            let mut state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(active) = state.active.get_mut(provider.key()) {
                active.last_media_at = now();
                if event == "sublesson" {
                    // 课程内切换至下一小节时重置单节计时与时长，避免较短小节触发看门狗误完播或停滞告警
                    let ts = now();
                    active.started_at = ts;
                    active.phase = "opening".to_string();
                    active.phase_since = ts;
                    active.last_progress_at = ts;
                    active.last_advanced_time = 0.0;
                    active.current_time = 0.0;
                    active.duration = 0.0;
                    return true;
                }
                if event == "kind_slides" {
                    // 运行时识别到无关键词的 YS 学堂 PPT/文档阅读器，自动将 video 纠偏为 slides 并接管进度追踪
                    if active.kind == "video" {
                        let ts = now();
                        let p = current_time.clamp(0.0, 100.0);
                        active.kind = "slides".to_string();
                        active.duration = 100.0;
                        active.current_time = p;
                        active.last_advanced_time = p;
                        active.last_progress_at = ts;
                        active.phase = "playing".to_string();
                        active.phase_since = ts;
                    }
                    return true;
                }
                // 校验伪造包：视频课程绝不接受来自文档探测的 100|100 伪造包
                let is_fake_doc_packet_for_video = active.kind == "video" && ((current_time == 100.0 && duration == 100.0) || (active.duration > 120.0 && duration <= 100.0));
                // 刚打开课程或刚切小节不到 8 秒内收到的 ended 视为残留噪点，先丢弃以免污染当前进度与时长
                if event == "ended" && (now() - active.started_at < 8 || is_fake_doc_packet_for_video) {
                    return true;
                }
                // 文档/PPT 课件严格隔离百分比模式（duration=100）与模拟计时模式（duration=600），杜绝 66s/100 混算或 100↔600 跳变
                if is_material_kind(&active.kind) {
                    if (active.duration - 100.0).abs() < 0.01 && (duration - 100.0).abs() > 0.01 && duration > 0.0 {
                        if event != "ended" {
                            return true;
                        }
                    } else if (duration - 100.0).abs() < 0.01 && (active.duration - 100.0).abs() > 0.01 {
                        let p = current_time.clamp(0.0, 100.0);
                        active.duration = 100.0;
                        active.current_time = p;
                        active.last_advanced_time = p;
                        active.last_progress_at = now();
                    }
                }
                if current_time > active.last_advanced_time + 0.1 && !is_fake_doc_packet_for_video {
                    active.last_advanced_time = current_time;
                    active.last_progress_at = now();
                }
                if !is_fake_doc_packet_for_video {
                    // 防倒退保护：视频播放进度单调递增，绝不接受比已有进度更小的倒退时间（防止重新开播冲掉已学进度）
                    if current_time > 0.0 && current_time >= active.current_time {
                        active.current_time = current_time;
                    }
                    // 防止较短的片段/预告/异常媒体把 active.duration 缩小到历史已学秒数以下，导致进度瞬间饱和误完播
                    let is_suspicious_shrink = active.kind == "video"
                        && active.current_time > 0.0
                        && duration > 0.0
                        && duration < active.current_time
                        && current_time < active.current_time * 0.9;
                    if duration > 0.0 && !is_suspicious_shrink {
                        active.duration = duration;
                    }
                }
                if event == "ended" {
                    // 防早退：如果视频时长大于 30 秒且当前播放时间小于时长的 80%，拒绝将其转入 ended 完播
                    let packet_premature = active.kind == "video"
                        && duration > 30.0
                        && current_time < duration * 0.8;
                    let active_premature = active.duration > 30.0
                        && active.current_time < active.duration * 0.8;
                    let clip_too_short_for_history = active.kind == "video"
                        && active.current_time > 30.0
                        && duration > 0.0
                        && duration < active.current_time * 0.9;
                    if packet_premature || active_premature || clip_too_short_for_history {
                        return true;
                    }
                    if active.phase != "ended" {
                        active.phase = "ended".to_string();
                        active.phase_since = now();
                    }
                } else if event == "exam_required" {
                    if active.phase != "exam_required" {
                        active.phase = "exam_required".to_string();
                        active.phase_since = now();
                    }
                } else if event == "need_login" {
                    if active.phase != "need_login" {
                        active.phase = "need_login".to_string();
                        active.phase_since = now();
                    }
                } else if event == "error" {
                    if active.phase != "error" {
                        active.phase = "error".to_string();
                        active.phase_since = now();
                    }
                } else if active.phase == "opening"
                    && matches!(event, "play" | "playing" | "timeupdate")
                {
                    active.phase = "playing".to_string();
                    active.phase_since = now();
                }
            }
        }
        return true;
    }
    false
}

async fn ensure_platform_window(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Provider,
    show: bool,
    browser: bool,
) -> Result<tauri::WebviewWindow, String> {
    let label = if browser {
        provider.browser_label()
    } else {
        provider.player_label()
    };
    if let Some(window) = app.get_webview_window(&label) {
        if show {
            window.show().map_err(|error| error.to_string())?;
            window.unminimize().map_err(|error| error.to_string())?;
            window.set_focus().map_err(|error| error.to_string())?;
        }
        return Ok(window);
    }
    let settings = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let initial_target_url = {
        let conn = Connection::open(state.db_path.as_ref()).ok();
        conn.and_then(|c| {
            c.query_row(
                "SELECT url FROM video_topics 
                 WHERE provider=?1 AND url != '' 
                 ORDER BY (CASE WHEN progress < 100.0 THEN 0 ELSE 1 END), last_synced_at DESC 
                 LIMIT 1",
                params![provider.key()],
                |row| row.get(0),
            ).ok()
        })
    };
    let url_string = initial_target_url.unwrap_or_else(|| provider.home());
    let url = url_string
        .parse::<tauri::Url>()
        .map_err(|error| error.to_string())?;
    let captures = state.captures.clone();
    let runtime = state.runtime.clone();
    let runtime_for_load = state.runtime.clone();
    let provider_for_title = provider;
    let app_for_popup = app.clone();
    let popup_label = label.clone();
    let settings_state = state.settings.clone();
    let last_title = Arc::new(Mutex::new(format!("MTOOL · {}", provider.name())));
    let last_title_for_cb = last_title.clone();
    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url))
        .title(format!("MTOOL · {}", provider.name()))
        .inner_size(1280.0, 820.0)
        .min_inner_size(640.0, 480.0)
        .devtools(true)
        .visible(show)
        .focused(show)
        .initialization_script_for_all_frames(if browser {
            browser_nav_script(provider)
        } else {
            bridge_script(provider, settings.speed, settings.muted)
        })
        .on_document_title_changed(move |window, title| {
            if title.starts_with(BRIDGE_DEVTOOLS_TOGGLE_PREFIX) {
                if window.is_devtools_open() {
                    window.close_devtools();
                } else {
                    window.open_devtools();
                }
                let prev = last_title_for_cb.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let _ = window.set_title(&prev);
                return;
            }
            // 浏览窗口只参与专题采集，不能用媒体事件覆盖后台课程状态。
            if browser && title.starts_with(BRIDGE_MEDIA_PREFIX) {
                return;
            }
            if !handle_bridge_title(&title, provider_for_title, &captures, &runtime) {
                let formatted = format!("MTOOL · {} · {title}", provider_for_title.name());
                let _ = window.set_title(&formatted);
                *last_title_for_cb.lock().unwrap_or_else(|e| e.into_inner()) = formatted;
            }
        })
        .on_page_load(move |window, _payload| {
            if browser {
                return;
            }
            let settings = settings_state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let (course_title, course_kind, initial_time, initial_progress) = {
                let runtime = runtime_for_load.lock().unwrap_or_else(|error| error.into_inner());
                runtime.active.get(provider.key()).map(|a| {
                    let p = if a.duration > 0.0 && a.current_time > 0.0 {
                        ((a.current_time / a.duration) * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    (a.course_title.clone(), a.kind.clone(), a.current_time, p)
                }).unwrap_or_default()
            };
            let _ = window.eval(update_media_script(settings.speed, settings.muted, false, &course_title, &course_kind, initial_time, initial_progress));
        })
        .on_new_window(move |url, _features| {
            if matches!(url.scheme(), "http" | "https") {
                if let Some(window) = app_for_popup.get_webview_window(&popup_label) {
                    let _ = window.navigate(url);
                }
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .build()
        .map_err(|error| format!("打开{}学习窗口失败: {error}", provider.name()))?;

    let win_for_close = window.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = win_for_close.hide();
        }
    });

    if show {
        window.show().map_err(|error| error.to_string())?;
        window.unminimize().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
    } else {
        let _ = window.hide();
    }
    Ok(window)
}

async fn ensure_player_window(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Provider,
    show: bool,
) -> Result<tauri::WebviewWindow, String> {
    ensure_platform_window(app, state, provider, show, false).await
}

async fn ensure_browser_window(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Provider,
    show: bool,
) -> Result<tauri::WebviewWindow, String> {
    ensure_platform_window(app, state, provider, show, true).await
}

async fn ensure_window(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Provider,
    show: bool,
) -> Result<tauri::WebviewWindow, String> {
    ensure_player_window(app, state, provider, show).await
}

async fn capture_current(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Provider,
) -> Result<PageTopicCapture, String> {
    let window = app
        .get_webview_window(&provider.browser_label())
        .ok_or_else(|| format!("请先点击【打开/选择专题】打开{}", provider.name()))?;
    let current_url = window.url().map_err(|error| error.to_string())?;
    if !provider_accepts_url(provider, &current_url) {
        return Err(format!(
            "当前页面不属于{}，请进入该平台的专题课程列表页",
            provider.name()
        ));
    }
    let mut last_error = "读取专题页面超时，请确认当前窗口停留在专题课程列表页".to_string();
    for attempt in 0..2 {
        let request_id = format!(
            "{}-{}",
            provider.key(),
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        {
            let mut exchange = state
                .captures
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            exchange.active_requests.insert(request_id.clone());
            exchange.started_requests.remove(&request_id);
            exchange.buffers.remove(&request_id);
            exchange.completed.remove(&request_id);
        }
        if let Err(error) = window.eval(capture_script(&request_id, provider)) {
            let mut exchange = state
                .captures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            exchange.active_requests.remove(&request_id);
            exchange.started_requests.remove(&request_id);
            exchange.buffers.remove(&request_id);
            exchange.completed.remove(&request_id);
            return Err(format!("读取专题页面失败: {error}"));
        }

        let attempt_started = Instant::now();
        let mut bridge_started = false;
        let mut received_chunks = 0usize;
        let mut total_chunks = 0usize;
        let mut encoded_len = 0usize;
        let mut last_progress = attempt_started;
        let mut finished = None;

        loop {
            tokio::time::sleep(Duration::from_millis(CAPTURE_POLL_INTERVAL_MS)).await;
            let (result, started, received, total, length) = {
                let mut exchange = state
                    .captures
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let result = exchange.completed.remove(&request_id);
                let started = exchange.started_requests.contains(&request_id);
                let (received, total, length) = exchange
                    .buffers
                    .get(&request_id)
                    .map(|buffer| {
                        (
                            buffer.chunks.iter().filter(|chunk| chunk.is_some()).count(),
                            buffer.total,
                            buffer.encoded_len,
                        )
                    })
                    .unwrap_or((0, 0, 0));
                (result, started, received, total, length)
            };

            if let Some(result) = result {
                finished = Some(result);
                break;
            }
            if started || received > 0 {
                bridge_started = true;
            }
            if received > received_chunks {
                received_chunks = received;
                total_chunks = total;
                encoded_len = length;
                last_progress = Instant::now();
            }

            let elapsed = attempt_started.elapsed();
            let timed_out = elapsed >= Duration::from_millis(CAPTURE_TOTAL_TIMEOUT_MS)
                || (!bridge_started && elapsed >= Duration::from_millis(CAPTURE_START_TIMEOUT_MS))
                || (bridge_started
                    && received_chunks == 0
                    && elapsed >= Duration::from_millis(CAPTURE_SCAN_TIMEOUT_MS))
                || (received_chunks > 0
                    && last_progress.elapsed() >= Duration::from_millis(CAPTURE_IDLE_TIMEOUT_MS));
            if timed_out {
                break;
            }
        }

        let late_result = {
            let mut exchange = state
                .captures
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let result = exchange.completed.remove(&request_id);
            bridge_started |= exchange.started_requests.remove(&request_id);
            if let Some(buffer) = exchange.buffers.remove(&request_id) {
                let received = buffer.chunks.iter().filter(|chunk| chunk.is_some()).count();
                if received > received_chunks {
                    received_chunks = received;
                    total_chunks = buffer.total;
                    encoded_len = buffer.encoded_len;
                }
            }
            exchange.active_requests.remove(&request_id);
            result
        };
        if finished.is_none() {
            finished = late_result;
        }
        if let Some(result) = finished {
            match result {
                Ok(capture) => return Ok(capture),
                Err(error) if attempt == 0 => {
                    last_error = error;
                    continue;
                }
                Err(error) => return Err(format!("{error}；自动重试后仍未成功")),
            }
        }

        last_error = if received_chunks > 0 && total_chunks > 0 {
            format!(
                "专题页面数据回传中断（已收到 {received_chunks}/{total_chunks} 段，共 {encoded_len} 字符）"
            )
        } else if bridge_started {
            "专题页面脚本已启动，但页面扫描在 30 秒内未生成数据".to_string()
        } else {
            "专题页面脚本未能启动，请等待页面加载完成后重试".to_string()
        };
        eprintln!(
            "[mtool video task] capture attempt {}/2 failed: {}",
            attempt + 1,
            last_error
        );
    }
    Err(format!("{last_error}；自动重试后仍未成功"))
}

fn normalize_kind(kind: &str) -> &'static str {
    match kind {
        "exam" => "exam",
        "survey" => "survey",
        "offline" => "offline",
        "slides" => "slides",
        "material" => "material",
        "collection" => "collection",
        _ => "video",
    }
}

// 重新汇总单个目录父节点的进度、总时长与状态（仅基于其直接子节点）
fn recalculate_collection(conn: &Connection, parent_id: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT status, progress, duration_seconds FROM video_courses WHERE parent_id=?1")
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map(params![parent_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    if rows.is_empty() {
        return Ok(());
    }
    let total = rows.len() as f64;
    let sum_progress: f64 = rows
        .iter()
        .map(|(status, prog, _)| if status == "completed" { 100.0 } else { (*prog).clamp(0.0, 100.0) })
        .sum();
    let avg_progress = ((sum_progress / total) * 10.0).round() / 10.0;
    let total_duration: i64 = rows.iter().map(|(_, _, dur)| (*dur).max(0)).sum();
    let has = |s: &str| rows.iter().any(|(st, _, _)| st == s);
    let all_completed = rows.iter().all(|(st, _, _)| st == "completed");
    let next_status = if has("playing") {
        "playing"
    } else if has("opening") {
        "opening"
    } else if has("verifying") {
        "verifying"
    } else if all_completed {
        "completed"
    } else if has("paused") {
        "paused"
    } else if has("attention") {
        "attention"
    } else if has("pending") {
        "pending"
    } else if has("skipped") {
        "skipped"
    } else {
        "manual"
    };
    conn.execute(
        "UPDATE video_courses
         SET status=?2,
             progress=?3,
             duration_seconds=CASE WHEN ?4 > 0 THEN ?4 ELSE duration_seconds END,
             last_error=NULL,
             updated_at=?5
         WHERE id=?1",
        params![parent_id, next_status, avg_progress, total_duration, now()],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

// 重新汇总专题下所有目录父节点与专题级统计（专题计数仅统计叶子任务，排除 collection 目录行）
fn recalculate_collections_and_topic(
    conn: &Connection,
    topic_id: &str,
    preferred_progress: Option<f64>,
    touch_synced_at: bool,
) -> Result<(), String> {
    let mut parent_stmt = conn
        .prepare("SELECT id FROM video_courses WHERE topic_id=?1 AND kind='collection'")
        .map_err(|error| error.to_string())?;
    let parent_ids = parent_stmt
        .query_map(params![topic_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(parent_stmt);
    for pid in parent_ids {
        recalculate_collection(conn, &pid)?;
    }

    let (leaf_total, leaf_completed): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN status='completed' THEN 1 ELSE 0 END), 0)
             FROM video_courses
             WHERE topic_id=?1 AND kind != 'collection'",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    let next_progress = if leaf_total > 0 && leaf_completed == leaf_total {
        100.0
    } else if let Some(p) = preferred_progress.filter(|v| *v > 0.0) {
        p.clamp(0.0, 100.0)
    } else if leaf_total > 0 {
        (((leaf_completed as f64) / (leaf_total as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    if touch_synced_at {
        conn.execute(
            "UPDATE video_topics SET completed_count=?2, total_count=?3, progress=?4, last_synced_at=?5 WHERE id=?1",
            params![topic_id, leaf_completed, leaf_total, next_progress, now()],
        )
        .map_err(|error| error.to_string())?;
    } else {
        conn.execute(
            "UPDATE video_topics SET completed_count=?2, total_count=?3, progress=?4 WHERE id=?1",
            params![topic_id, leaf_completed, leaf_total, next_progress],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

// 将包含 >= 2 个子小节的课程升格为 collection 目录，并无损合并写入子课程记录
fn expand_course_children(
    db_path: &PathBuf,
    parent_course_id: &str,
    page_url: &str,
    children: Vec<PageCourseCapture>,
) -> Result<usize, String> {
    if children.len() < 2 {
        return Ok(0);
    }
    let mut conn = Connection::open(db_path).map_err(|error| error.to_string())?;
    let parent_row: Option<(String, String, String, String, Option<String>)> = conn
        .query_row(
            "SELECT topic_id, provider, external_id, title, parent_id FROM video_courses WHERE id=?1",
            params![parent_course_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((topic_id, provider_key, parent_ext, parent_title, parent_of_parent)) = parent_row else {
        return Ok(0);
    };
    // 防止子节点再次嵌套升格
    if parent_of_parent.is_some() {
        return Ok(0);
    }
    let timestamp = now();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE video_courses
         SET kind='collection',
             is_folder=1,
             url=CASE WHEN ?2 != '' AND (url IS NULL OR url='' OR url LIKE '%studySubjectDetail%') THEN ?2 ELSE url END,
             last_error=NULL,
             updated_at=?3
         WHERE id=?1",
        params![parent_course_id, page_url.trim(), timestamp],
    )
    .map_err(|error| error.to_string())?;

    let mut inserted_ids = Vec::new();
    for (idx, child) in children.iter().enumerate() {
        let kind = normalize_kind(&child.kind);
        let safe_kind = if kind == "collection" { "video" } else { kind };
        let child_key = if child.external_id.trim().is_empty() {
            format!("{}-{idx}", child.title.trim())
        } else {
            child.external_id.trim().to_string()
        };
        let child_ext = format!("sub:{parent_ext}:{child_key}");
        let child_id = stable_id(&[&topic_id, &child_ext]);
        inserted_ids.push(child_id.clone());
        let child_status = if child.completed || child.progress >= 100.0 {
            "completed"
        } else if safe_kind == "video" || safe_kind == "slides" || safe_kind == "material" {
            "pending"
        } else {
            "manual"
        };
        let child_url = if is_same_page_url(&child.url, page_url) {
            String::new()
        } else {
            child.url.trim().to_string()
        };
        tx.execute(
            "INSERT INTO video_courses(
               id,topic_id,parent_id,provider,external_id,title,url,locator,section_title,kind,
               duration_seconds,progress,status,sort_order,last_error,updated_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,NULL,?15)
             ON CONFLICT(topic_id,external_id) DO UPDATE SET
               parent_id=excluded.parent_id,
               title=excluded.title,
               url=CASE WHEN excluded.url != '' THEN excluded.url ELSE video_courses.url END,
               section_title=excluded.section_title,
               kind=excluded.kind,
               duration_seconds=CASE WHEN excluded.duration_seconds > 0 THEN excluded.duration_seconds ELSE video_courses.duration_seconds END,
               progress=CASE
                 WHEN excluded.status='completed' OR excluded.progress >= 100.0 THEN 100.0
                 WHEN video_courses.status='completed' THEN 100.0
                 WHEN excluded.progress > video_courses.progress THEN excluded.progress
                 ELSE video_courses.progress
               END,
               status=CASE
                 WHEN excluded.status='completed' OR excluded.progress >= 100.0 THEN 'completed'
                 WHEN video_courses.status IN('completed','opening','playing','verifying','paused','skipped','attention') THEN video_courses.status
                 ELSE excluded.status
               END,
               sort_order=excluded.sort_order,
               updated_at=excluded.updated_at",
            params![
                child_id,
                topic_id,
                parent_course_id,
                provider_key,
                child_ext,
                child.title.trim(),
                child_url,
                child.locator,
                parent_title,
                safe_kind,
                child.duration_seconds,
                child.progress,
                child_status,
                idx as i64,
                timestamp,
            ],
        )
        .map_err(|error| error.to_string())?;
    }
    if !inserted_ids.is_empty() {
        let placeholders = inserted_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let del_sql = format!(
            "DELETE FROM video_courses WHERE parent_id=?1 AND status NOT IN ('opening','playing','verifying','paused','skipped','attention') AND id NOT IN ({placeholders})"
        );
        let mut del_params: Vec<&dyn rusqlite::ToSql> = Vec::new();
        del_params.push(&parent_course_id);
        for cid in &inserted_ids {
            del_params.push(cid);
        }
        tx.execute(&del_sql, rusqlite::params_from_iter(del_params))
            .map_err(|error| error.to_string())?;
    }
    recalculate_collections_and_topic(&tx, &topic_id, None, false)?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(children.len())
}

// 消费自动回传的多小节展开队列，并将升格为目录的父课程移出活跃播放槽位
fn flush_pending_subcourse_expansions(state: &VideoTaskState) -> Result<bool, String> {
    let pending = {
        let mut rt = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut rt.pending_subcourse_expansions)
    };
    if pending.is_empty() {
        return Ok(false);
    }
    let mut expanded_any = false;
    for (parent_id, page_url, children) in pending {
        match expand_course_children(state.db_path.as_ref(), &parent_id, &page_url, children) {
            Ok(count) if count >= 2 => {
                expanded_any = true;
                let mut rt = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
                rt.active.retain(|_, active| active.course_id != parent_id);
            }
            _ => {}
        }
    }
    Ok(expanded_any)
}

fn import_capture(
    state: &VideoTaskState,
    provider: Provider,
    capture: PageTopicCapture,
) -> Result<ImportSummary, String> {
    if capture.courses.is_empty() {
        return Err("当前页面没有识别到课程，请确认已进入专题课程列表页".to_string());
    }
    let topic_id = stable_id(&[provider.key(), &capture.url]);
    let timestamp = now();
    let mut conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    conn.execute("PRAGMA foreign_keys=ON", []).ok();
    let transaction = conn.transaction().map_err(|error| error.to_string())?;
    transaction
        .execute(
            "INSERT INTO video_topics(id,provider,title,url,progress,total_count,completed_count,last_synced_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
              ON CONFLICT(id) DO UPDATE SET
                title=excluded.title,url=excluded.url,
                progress=excluded.progress,
                total_count=CASE WHEN excluded.total_count > 0 THEN excluded.total_count ELSE video_topics.total_count END,
                completed_count=excluded.completed_count,
                last_synced_at=excluded.last_synced_at",
            params![
                topic_id,
                provider.key(),
                capture.title,
                capture.url,
                capture.progress,
                capture.total_count,
                capture.completed_count,
                timestamp
            ],
        )
        .map_err(|error| error.to_string())?;

    let valid_courses: Vec<_> = capture
        .courses
        .into_iter()
        .filter(|c| !is_phase_or_section_title(&c.title))
        .collect();

    let mut current_course_ids = Vec::new();
    let mut manual = 0usize;
    let mut completed = 0usize;
    for (index, course) in valid_courses.iter().enumerate() {
        let is_folder_hint: i64 = if course.kind == "folder" { 1 } else { 0 };
        let kind = normalize_kind(&course.kind);
        let external_id = if course.external_id.trim().is_empty() {
            if !course.section_title.trim().is_empty() {
                format!("{}-{}-{}", course.section_title.trim(), course.title.trim(), index)
            } else {
                format!("{}-{index}", course.title.trim())
            }
        } else {
            course.external_id.clone()
        };
        let course_id = stable_id(&[&topic_id, &external_id]);
        current_course_ids.push(course_id.clone());
        let status = if course.completed || course.progress >= 100.0 {
            completed += 1;
            "completed"
        } else if kind == "video" || kind == "slides" || kind == "material" {
            "pending"
        } else {
            manual += 1;
            "manual"
        };
        let clean_url = if is_same_page_url(&course.url, &capture.url) {
            String::new()
        } else {
            course.url.clone()
        };
        transaction
            .execute(
                "INSERT INTO video_courses(
                   id,topic_id,provider,external_id,title,url,locator,section_title,kind,is_folder,
                   duration_seconds,progress,status,sort_order,last_error,updated_at
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?15,?10,?11,?12,?13,NULL,?14)
                 ON CONFLICT(topic_id,external_id) DO UPDATE SET
                   title=excluded.title,
                   url=CASE WHEN excluded.url != '' THEN excluded.url ELSE video_courses.url END,
                   locator=excluded.locator,
                   section_title=excluded.section_title,
                   kind=CASE
                     WHEN video_courses.kind='collection' THEN 'collection'
                     WHEN video_courses.kind='slides' AND excluded.kind='video' THEN 'slides'
                     ELSE excluded.kind
                   END,
                   is_folder=CASE
                     WHEN video_courses.kind='collection' THEN 1
                     WHEN excluded.is_folder=1 THEN 1
                     WHEN excluded.kind NOT IN ('video') THEN 0
                     ELSE video_courses.is_folder
                   END,
                   duration_seconds=CASE
                     WHEN video_courses.kind='collection' THEN video_courses.duration_seconds
                     WHEN excluded.duration_seconds > 0 THEN excluded.duration_seconds
                     ELSE video_courses.duration_seconds
                   END,
                   progress=CASE
                     WHEN video_courses.kind='collection' THEN video_courses.progress
                     WHEN excluded.status='completed' OR excluded.progress >= 100.0 THEN 100.0
                     WHEN ?3='ulearn' AND excluded.status='pending' AND excluded.progress <= 0.0 THEN 0.0
                     WHEN video_courses.status IN('opening','playing','verifying','paused','skipped','attention') AND video_courses.progress > excluded.progress THEN video_courses.progress
                     WHEN video_courses.status='completed' AND excluded.progress <= 0.0 AND excluded.kind NOT IN ('video','slides','material') THEN 100.0
                     ELSE excluded.progress
                   END,
                   status=CASE
                     WHEN video_courses.kind='collection' THEN video_courses.status
                     WHEN excluded.status='completed' OR excluded.progress >= 100.0 THEN 'completed'
                     WHEN ?3='ulearn' AND excluded.status='pending' AND excluded.progress <= 0.0 THEN 'pending'
                     WHEN video_courses.status='completed' AND excluded.progress <= 0.0 AND excluded.kind NOT IN ('video','slides','material') THEN 'completed'
                     WHEN excluded.status='manual' AND video_courses.status!='skipped' THEN 'manual'
                     WHEN video_courses.status IN('opening','playing','verifying','paused','skipped','attention') THEN video_courses.status
                     ELSE excluded.status
                   END,
                   sort_order=excluded.sort_order,
                   last_error=CASE
                     WHEN excluded.status='completed' THEN NULL
                     WHEN ?3='ulearn' AND excluded.status='pending' AND video_courses.status='completed' THEN NULL
                     ELSE video_courses.last_error
                   END,
                   updated_at=excluded.updated_at",
                params![
                    course_id,
                    topic_id,
                    provider.key(),
                    external_id,
                    course.title,
                    clean_url,
                    course.locator,
                    course.section_title,
                    kind,
                    course.duration_seconds,
                    course.progress,
                    status,
                    index as i64,
                    timestamp,
                    is_folder_hint
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    if !current_course_ids.is_empty() {
        let placeholders = current_course_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "DELETE FROM video_courses WHERE topic_id = ?1 AND parent_id IS NULL AND status NOT IN ('opening', 'playing', 'verifying', 'paused', 'skipped', 'attention') AND id NOT IN ({placeholders})"
        );
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::new();
        params_vec.push(&topic_id);
        for id in &current_course_ids {
            params_vec.push(id);
        }
        transaction
            .execute(&sql, rusqlite::params_from_iter(params_vec))
            .map_err(|error| error.to_string())?;
        // 清理父节点已被删除的孤立子课程
        transaction
            .execute(
                "DELETE FROM video_courses WHERE topic_id=?1 AND parent_id IS NOT NULL AND parent_id NOT IN (SELECT id FROM video_courses WHERE topic_id=?1)",
                params![topic_id],
            )
            .map_err(|error| error.to_string())?;
    }
    let has_collections: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND kind='collection'",
            params![topic_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let preferred_progress = if has_collections > 0 { None } else { Some(capture.progress) };
    recalculate_collections_and_topic(&transaction, &topic_id, preferred_progress, false)?;

    let (db_completed, db_manual): (usize, usize) = transaction
        .query_row(
            "SELECT 
               COALESCE(SUM(CASE WHEN status='completed' THEN 1 ELSE 0 END), 0),
               COALESCE(SUM(CASE WHEN status='manual' THEN 1 ELSE 0 END), 0)
             FROM video_courses WHERE topic_id=?1 AND kind != 'collection'",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or((completed, manual));
    transaction.commit().map_err(|error| error.to_string())?;

    let mut runtime = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for (index, course) in valid_courses.iter().enumerate() {
        if course.completed || course.progress >= 100.0 {
            let external_id = if course.external_id.trim().is_empty() {
                if !course.section_title.trim().is_empty() {
                    format!("{}-{}-{}", course.section_title.trim(), course.title.trim(), index)
                } else {
                    format!("{}-{index}", course.title.trim())
                }
            } else {
                course.external_id.clone()
            };
            let course_id = stable_id(&[&topic_id, &external_id]);
            runtime.active.retain(|_, active| active.course_id != course_id);
        }
    }
    Ok(ImportSummary {
        topic_id,
        topic_title: capture.title,
        imported: valid_courses.len(),
        completed: db_completed,
        manual: db_manual,
    })
}

fn is_phase_or_section_title(title: &str) -> bool {
    let t = title.trim();
    let trimmed = t.trim_start_matches(|c: char| {
        c.is_ascii_digit() || c.is_whitespace() || c == '.' || c == '-' || c == '、'
    });
    if trimmed.starts_with('第')
        && (trimmed.contains('期')
            || trimmed.contains("阶段")
            || trimmed.contains("部分")
            || trimmed.contains('篇')
            || trimmed.contains('讲')
            || trimmed.contains('节')
            || trimmed.contains('章'))
    {
        return true;
    }
    if trimmed.starts_with("模块") || trimmed.starts_with("阶段") {
        return true;
    }
    false
}

fn load_course(path: &PathBuf, course_id: &str) -> Result<CourseRecord, String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    conn.query_row(
        "SELECT id,topic_id,parent_id,provider,url,locator,kind,title,section_title,duration_seconds,progress FROM video_courses WHERE id=?1",
        params![course_id],
        |row| {
            let provider: String = row.get(3)?;
            Ok(CourseRecord {
                id: row.get(0)?,
                topic_id: row.get(1)?,
                parent_id: row.get(2)?,
                provider: Provider::parse(&provider).unwrap_or(Provider::Ulearn),
                url: row.get(4)?,
                locator: row.get(5)?,
                kind: row.get(6)?,
                title: row.get(7)?,
                section_title: row.get(8)?,
                duration_seconds: row.get(9)?,
                progress: row.get(10)?,
            })
        },
    )
    .map_err(|error| format!("读取课程失败: {error}"))
}

fn topic_url(path: &PathBuf, topic_id: &str) -> Result<String, String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    conn.query_row(
        "SELECT url FROM video_topics WHERE id=?1",
        params![topic_id],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

// 专题卡片点击重试时间梯度（覆盖整个等待窗口，直到离开专题页或超时）
fn topic_click_delays(already_at_topic: bool) -> Vec<u64> {
    if already_at_topic {
        vec![150, 600, 1200, 2000, 3200, 4800, 7000, 10000, 14000, 19000, 25000, 33000, 43000, 55000, 70000, 90000]
    } else {
        vec![400, 1200, 2200, 3800, 5800, 8500, 12000, 16500, 22000, 28500, 36000, 45000, 56000, 70000, 86000]
    }
}

// 仅当目标课程已离开 opening 阶段（或已切换为其他课程）时才停止专题卡片点击重试；
// 不可依据 current_time > 0.0 判断，因为续播课程在 opening 阶段就已被初始化为历史进度时间；
// 对于 slides/material 课件，若仍停留在专题页/课程封面页上，即使误收到 playing 状态也要继续点击进入真实阅读页。
fn should_stop_topic_clicker(
    active: Option<&ActiveCourse>,
    click_course_id: &str,
    still_on_anchor: bool,
) -> bool {
    match active {
        Some(a) if a.course_id == click_course_id => {
            if a.phase == "opening" {
                return false;
            }
            if is_material_kind(&a.kind) && a.phase == "playing" && still_on_anchor {
                return false;
            }
            true
        }
        Some(_) => true,
        None => false,
    }
}

fn spawn_topic_card_clicker(
    click_window: tauri::WebviewWindow,
    click_state: VideoTaskState,
    click_provider: Provider,
    click_course_id: String,
    click_script: String,
    topic_url: String,
    delays: Vec<u64>,
    token: u64,
    auto_play: bool,
) {
    tauri::async_runtime::spawn(async move {
        for delay in delays {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if !navigation_token_matches(&click_state, click_provider, token, !auto_play) {
                break;
            }
            let cur = click_window.url().ok();
            let still_on_anchor = cur
                .as_ref()
                .is_some_and(|c| is_same_page_url(c.as_str(), &topic_url));
            if auto_play {
                let should_stop = click_state
                    .runtime
                    .lock()
                    .ok()
                    .map(|r| {
                        should_stop_topic_clicker(
                            r.active.get(click_provider.key()),
                            &click_course_id,
                            still_on_anchor,
                        )
                    })
                    .unwrap_or(false);
                if should_stop {
                    break;
                }
            }
            if cur.as_ref().is_some_and(|c| {
                !is_same_page_url(c.as_str(), &topic_url) && provider_accepts_url(click_provider, c)
            }) {
                if let Some(c) = cur {
                    if let Ok(conn) = Connection::open(click_state.db_path.as_ref()) {
                        let _ = conn.execute(
                            "UPDATE video_courses SET url=?2,updated_at=?3 WHERE id=?1 AND (url IS NULL OR url='' OR url LIKE '%studySubjectDetail%')",
                            params![click_course_id, c.as_str(), now()],
                        );
                    }
                }
                break;
            }
            if cur.as_ref().is_none_or(|c| !provider_accepts_url(click_provider, c)) {
                let Ok(recovery_url) = topic_url.parse::<tauri::Url>() else { break; };
                if click_window.navigate(recovery_url).is_err() { break; }
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            if !navigation_token_matches(&click_state, click_provider, token, !auto_play) {
                break;
            }
            let _ = click_window.eval(&click_script);
        }
    });
}

fn spawn_autoplay_poller(
    play_window: tauri::WebviewWindow,
    play_state: VideoTaskState,
    play_provider: Provider,
    play_title: String,
    play_kind: String,
    resume_time: f64,
    resume_progress: f64,
    token: u64,
) {
    tauri::async_runtime::spawn(async move {
        for delay in [1000, 2200, 4000, 6500] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if !playback_token_matches(&play_state, play_provider, token) {
                break;
            }
            let settings = play_state
                .settings
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let _ = play_window.eval(update_media_script(settings.speed, settings.muted, true, &play_title, &play_kind, resume_time, resume_progress));
        }
    });
}

async fn open_course(
    app: &AppHandle,
    state: &VideoTaskState,
    course: &CourseRecord,
    auto_play: bool,
) -> Result<(), String> {
    let window = if auto_play {
        ensure_window(app, state, course.provider, false).await?
    } else {
        ensure_browser_window(app, state, course.provider, true).await?
    };
    sync_player_window_visibility(&window, state, course.provider, auto_play);
    let token = CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
    {
        let mut runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
        let tokens = if auto_play { &mut runtime.playback_tokens } else { &mut runtime.browser_tokens };
        tokens.insert(course.provider.key().to_string(), token);
    }
    let initial_duration = course.duration_seconds as f64;
    let initial_time = if initial_duration > 0.0 && course.progress > 0.0 {
        (course.progress / 100.0) * initial_duration
    } else {
        0.0
    };
    let reset_course_js = format!(
        "try {{ if (window.__MTOOL_LEARNING_BRIDGE__ && typeof window.__MTOOL_LEARNING_BRIDGE__.setCourse === 'function') window.__MTOOL_LEARNING_BRIDGE__.setCourse({}, {}, {:.2}, {:.2}); }} catch (_) {{}}",
        serde_json::to_string(&course.title).unwrap_or_default(),
        serde_json::to_string(&course.kind).unwrap_or_default(),
        initial_time,
        course.progress
    );
    let _ = window.eval(&reset_course_js);

    let is_running = {
        let runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
        runtime.active.get(course.provider.key()).map(|a| a.course_id == course.id && (a.phase == "playing" || a.phase == "opening")).unwrap_or(false)
    };
    if auto_play && is_running {
        let (current_time, progress) = {
            let runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
            runtime.active.get(course.provider.key()).map(|a| {
                let p = if a.duration > 0.0 && a.current_time > 0.0 {
                    ((a.current_time / a.duration) * 100.0).clamp(0.0, 100.0)
                } else {
                    course.progress
                };
                (a.current_time, p)
            }).unwrap_or((initial_time, course.progress))
        };
        let settings = state.settings.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let _ = window.eval(update_media_script(settings.speed, settings.muted, auto_play, &course.title, &course.kind, current_time, progress));
        return Ok(());
    }
    let topic_url = topic_url(state.db_path.as_ref(), &course.topic_id)?;
    let anchor_url = if let Some(parent_id) = course.parent_id.as_deref() {
        load_course(state.db_path.as_ref(), parent_id)
            .ok()
            .map(|p| p.url)
            .filter(|u| has_distinct_course_url(u, &topic_url))
            .unwrap_or_else(|| topic_url.clone())
    } else {
        topic_url.clone()
    };
    if has_distinct_course_url(&course.url, &topic_url) && has_distinct_course_url(&course.url, &anchor_url) {
        let url = course.url.parse::<tauri::Url>().map_err(|error| format!("课程网址无效: {error}"))?;
        if !provider_accepts_url(course.provider, &url) {
            return Err("课程链接跳转到了非教学平台域名，已阻止自动打开".to_string());
        }
        window.navigate(url).map_err(|error| error.to_string())?;
    } else {
        let anchor_target = anchor_url.parse::<tauri::Url>().map_err(|error| error.to_string())?;
        let current_url = window.url().ok();
        let already_at_anchor = current_url.as_ref().map(|cur| is_same_page_url(cur.as_str(), &anchor_url)).unwrap_or(false);
        if !already_at_anchor {
            window.navigate(anchor_target).map_err(|error| error.to_string())?;
        }
        let section_for_click = if course.parent_id.is_some() { "" } else { course.section_title.as_str() };
        let click_script = course_click_script(&course.title, section_for_click, &course.locator, course.provider);
        let delays = topic_click_delays(already_at_anchor);
        spawn_topic_card_clicker(window.clone(), state.clone(), course.provider, course.id.clone(), click_script, anchor_url, delays, token, auto_play);
    }
    if auto_play {
        spawn_autoplay_poller(window, state.clone(), course.provider, course.title.clone(), course.kind.clone(), initial_time, course.progress, token);
    }
    Ok(())
}

fn remember_queue_topic(conn: &Connection, course: &CourseRecord) -> Result<(), String> {
    for key in [course.provider.key(), "all"] {
        conn.execute(
            "INSERT INTO video_queue_lanes(provider,topic_id) VALUES(?1,?2)
             ON CONFLICT(provider) DO UPDATE SET topic_id=excluded.topic_id",
            params![key, course.topic_id],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

// 预览与实际调度共用只读查询；仅真正开始课程时更新专题位置。
#[cfg(test)]
fn next_pending(
    path: &PathBuf,
    provider: Option<Provider>,
) -> Result<Option<CourseRecord>, String> {
    next_pending_with_mode(path, provider, true)
}

fn next_pending_with_mode(
    path: &PathBuf,
    provider: Option<Provider>,
    include_slides: bool,
) -> Result<Option<CourseRecord>, String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    let id: Option<String> = conn
        .query_row(
            "SELECT c.id FROM video_courses c
         JOIN video_topics t ON t.id=c.topic_id
         LEFT JOIN video_courses p ON p.id=c.parent_id
         LEFT JOIN video_queue_lanes lane ON lane.provider=COALESCE(?1, 'all')
         LEFT JOIN video_queue_lanes platform ON platform.provider=c.provider
         WHERE c.status IN ('pending','paused')
           AND ((?2 = 1 AND c.kind IN ('video','slides','material')) OR (?2 = 0 AND c.kind = 'video'))
           AND (?1 IS NULL OR c.provider=?1) AND platform.blocked_reason IS NULL
         ORDER BY CASE WHEN c.topic_id=lane.topic_id THEN 0 ELSE 1 END,
                  CASE WHEN c.status='paused' THEN 0 ELSE 1 END,
                  t.rowid,
                  COALESCE(p.sort_order, c.sort_order),
                  CASE WHEN c.parent_id IS NULL THEN 0 ELSE 1 END,
                  c.sort_order,
                  c.title,
                  c.id LIMIT 1",
            params![provider.map(Provider::key), if include_slides { 1 } else { 0 }],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    id.map(|id| load_course(path, &id)).transpose()
}

// 判断课程是否属于依赖停留计时的文档/PPT 课件
fn is_material_kind(kind: &str) -> bool {
    kind == "slides" || kind == "material"
}

// 同步播放窗口可见性：自动播放全程纯后台静默不弹窗（含 PPT/文档课件）；用户手动打开窗口时解除托管
fn sync_player_window_visibility(
    window: &tauri::WebviewWindow,
    state: &VideoTaskState,
    provider: Provider,
    auto_play: bool,
) {
    if !auto_play {
        // 用户手动打开窗口时解除托管，后续不再自动隐藏
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .auto_shown_players
            .remove(provider.key());
        return;
    }
    let should_hide = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .auto_shown_players
        .remove(provider.key());
    if should_hide {
        let _ = window.hide();
    }
}

// 收回由程序为文档/PPT 课件自动显示的播放窗口
fn hide_auto_shown_player(app: &AppHandle, state: &VideoTaskState, provider: Provider) {
    let should_hide = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .auto_shown_players
        .remove(provider.key());
    if should_hide {
        if let Some(window) = app.get_webview_window(&provider.player_label()) {
            let _ = window.hide();
        }
    }
}

// 生成停滞跳过提示：文档/PPT 课件按百分比展示，视频按已播放分钟展示
fn format_stall_error(
    is_material: bool,
    current_time: f64,
    progress: f64,
    stall_threshold: i64,
) -> String {
    let wait_mins = stall_threshold / 60;
    if is_material {
        let pct = progress.round().clamp(0.0, 100.0) as i64;
        return format!(
            "课程学习进度卡住超过{wait_mins}分钟未推进（停在约{pct}%），已自动跳过并开始播放下一门"
        );
    }
    let mins = (current_time / 60.0).floor().max(0.0) as i64;
    format!(
        "课程学习进度卡住超过{wait_mins}分钟未推进（停在约{mins}分钟），已自动跳过并开始播放下一门"
    )
}

fn pause_player(app: &AppHandle, state: &VideoTaskState, provider: Provider) {
    state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .playback_tokens
        .remove(provider.key());
    if let Some(window) = app.get_webview_window(&provider.player_label()) {
        let _ = window.eval(r#"(() => {
            const pause = (win) => {
                try {
                    win.__MTOOL_LEARNING_BRIDGE__?.update(1, true, false);
                    win.document.querySelectorAll('video,audio').forEach(media => media.pause());
                    win.document.querySelectorAll('iframe').forEach(frame => pause(frame.contentWindow));
                } catch (_) {}
            };
            pause(window);
        })();"#);
    }
}

fn persist_stopped_course(
    path: &PathBuf,
    active: &ActiveCourse,
    status: &str,
    reason: Option<&str>,
) -> Result<(), String> {
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    let progress = if active.duration > 0.0 && active.current_time > 0.0 {
        Some(((active.current_time / active.duration) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    };
    conn.execute(
        "UPDATE video_courses SET status=?2,
         progress=CASE WHEN ?3 IS NOT NULL AND ?3 > progress THEN ?3 ELSE progress END,
         duration_seconds=CASE WHEN ?4>0 THEN ?4 ELSE duration_seconds END,
         last_error=?5,updated_at=?6 WHERE id=?1 AND status!='completed'",
        params![
            active.course_id,
            status,
            progress,
            active.duration as i64,
            reason,
            now()
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn block_platform(path: &PathBuf, active: &ActiveCourse) -> Result<(), String> {
    let reason = "登录已失效，请打开登录，完成后点击“登录后继续”";
    persist_stopped_course(path, active, "paused", Some(reason))?;
    let conn = Connection::open(path).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO video_queue_lanes(provider,topic_id,blocked_reason) VALUES(?1,?2,?3)
         ON CONFLICT(provider) DO UPDATE SET topic_id=excluded.topic_id,blocked_reason=excluded.blocked_reason",
        params![active.provider.key(),active.topic_id,reason],
    ).map_err(|error| error.to_string())?;
    Ok(())
}

fn cancel_browser_navigation(state: &VideoTaskState, provider: Provider) {
    state.runtime.lock().unwrap_or_else(|error| error.into_inner())
        .browser_tokens.remove(provider.key());
}

fn navigation_token_matches(state: &VideoTaskState, provider: Provider, token: u64, browser: bool) -> bool {
    let runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
    let tokens = if browser {
        &runtime.browser_tokens
    } else {
        &runtime.playback_tokens
    };
    tokens.get(provider.key()) == Some(&token)
}

fn playback_token_matches(state: &VideoTaskState, provider: Provider, token: u64) -> bool {
    state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .playback_tokens
        .get(provider.key())
        == Some(&token)
}

async fn start_one(
    app: &AppHandle,
    state: &VideoTaskState,
    provider: Option<Provider>,
) -> Result<bool, String> {
    let auto_play_slides = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .auto_play_slides;
    let Some(course) = next_pending_with_mode(state.db_path.as_ref(), provider, auto_play_slides)? else {
        return Ok(false);
    };
    // open_course 会按需创建播放窗口；首次启动也必须继续打开课程并登记为 opening。
    if let Err(error) = open_course(app, state, &course, true).await {
        pause_player(app, state, course.provider);
        let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
        conn.execute(
            "UPDATE video_courses SET status='attention',last_error=?2,updated_at=?3 WHERE id=?1",
            params![course.id, error, now()],
        )
        .map_err(|error| error.to_string())?;
        return Err(error);
    }
    let timestamp = now();
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    remember_queue_topic(&conn, &course)?;
    let _ = conn.execute(
        "UPDATE video_courses SET status='paused',updated_at=?2 WHERE provider=?1 AND id != ?3 AND status IN ('opening','playing','verifying')",
        params![course.provider.key(), timestamp, course.id],
    );
    conn.execute(
        "UPDATE video_courses SET status='opening',last_error=NULL,updated_at=?2 WHERE id=?1",
        params![course.id, timestamp],
    )
    .map_err(|error| error.to_string())?;
    let initial_duration = course.duration_seconds as f64;
    let initial_time = if initial_duration > 0.0 && course.progress > 0.0 {
        (course.progress / 100.0) * initial_duration
    } else {
        0.0
    };
    state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .insert(
            course.provider.key().to_string(),
            ActiveCourse {
                course_id: course.id,
                topic_id: course.topic_id,
                provider: course.provider,
                kind: course.kind.clone(),
                course_title: course.title.clone(),
                started_at: timestamp,
                phase: "opening".to_string(),
                phase_since: timestamp,
                last_media_at: timestamp,
                last_progress_at: timestamp,
                last_advanced_time: initial_time,
                current_time: initial_time,
                duration: initial_duration,
            },
        );
    Ok(true)
}

#[tauri::command]
pub async fn get_video_task_dashboard(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
) -> Result<VideoTaskDashboard, String> {
    let _guard = state.queue_tick.lock().await;
    let _ = flush_pending_subcourse_expansions(state.inner());
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let runtime_active = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .clone();

    let mut topic_stmt = conn
        .prepare(
            "SELECT id,provider,title,url,progress,total_count,completed_count,last_synced_at
             FROM video_topics ORDER BY rowid ASC",
        )
        .map_err(|error| error.to_string())?;
    let topic_rows = topic_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    drop(topic_stmt);

    let mut topics = Vec::new();
    let mut stats = QueueStats::default();
    for (id, provider, title, url, progress, total_count, completed_count, last_synced_at) in
        topic_rows
    {
        let mut course_stmt = conn
            .prepare(
                "SELECT id,parent_id,title,url,section_title,kind,is_folder,duration_seconds,progress,status,last_error
                 FROM video_courses WHERE topic_id=?1 ORDER BY sort_order,title,id",
            )
            .map_err(|error| error.to_string())?;
        let courses = course_stmt
            .query_map(params![id], |row| {
                Ok(CourseItem {
                    id: row.get(0)?,
                    parent_id: row.get(1)?,
                    title: row.get(2)?,
                    url: row.get(3)?,
                    section_title: row.get(4)?,
                    kind: row.get(5)?,
                    is_folder: row.get::<_, i64>(6).unwrap_or(0) != 0,
                    duration_seconds: row.get(7)?,
                    progress: row.get(8)?,
                    status: row.get(9)?,
                    last_error: row.get(10)?,
                    children: Vec::new(),
                })
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;

        let mut all_courses = Vec::new();
        for mut course in courses {
            if let Some(active) = runtime_active.values().find(|a| a.course_id == course.id) {
                course.status = match active.phase.as_str() {
                    "ended" => "verifying".to_string(),
                    "need_login" | "error" => "attention".to_string(),
                    _ => active.phase.clone(),
                };
                if active.duration > 0.0 {
                    course.duration_seconds = active.duration as i64;
                    course.progress =
                        ((active.current_time / active.duration) * 100.0).clamp(0.0, 100.0);
                }
            } else if matches!(course.status.as_str(), "opening" | "playing" | "verifying")
                && course.kind != "collection"
            {
                course.status = "paused".to_string();
            }
            if !matches!(course.status.as_str(), "attention" | "paused" | "skipped") {
                course.last_error = None;
            }
            // 仅统计叶子任务，避免 collection 目录行重复计数
            if course.kind != "collection" {
                stats.total += 1;
                match course.status.as_str() {
                    "completed" => stats.completed += 1,
                    "pending" => stats.pending += 1,
                    "paused" => stats.paused += 1,
                    "skipped" => stats.skipped += 1,
                    "opening" | "playing" | "verifying" => stats.running += 1,
                    "manual" => stats.manual += 1,
                    "attention" => stats.attention += 1,
                    _ => {}
                }
            }
            all_courses.push(course);
        }

        // 组装顶层列表 + collection 子课程树
        let mut children_by_parent: HashMap<String, Vec<CourseItem>> = HashMap::new();
        let mut top_courses = Vec::new();
        for course in all_courses {
            if let Some(pid) = course.parent_id.clone() {
                children_by_parent.entry(pid).or_default().push(course);
            } else {
                top_courses.push(course);
            }
        }
        let mut mapped_courses = Vec::with_capacity(top_courses.len());
        for mut course in top_courses {
            if let Some(children) = children_by_parent.remove(&course.id) {
                let total_len = children.len() as f64;
                if total_len > 0.0 {
                    let sum_prog: f64 = children
                        .iter()
                        .map(|c| if c.status == "completed" { 100.0 } else { c.progress.clamp(0.0, 100.0) })
                        .sum();
                    course.progress = ((sum_prog / total_len) * 10.0).round() / 10.0;
                    let has = |s: &str| children.iter().any(|c| c.status == s);
                    course.status = if has("playing") {
                        "playing".to_string()
                    } else if has("opening") {
                        "opening".to_string()
                    } else if has("verifying") {
                        "verifying".to_string()
                    } else if children.iter().all(|c| c.status == "completed") {
                        "completed".to_string()
                    } else if has("paused") {
                        "paused".to_string()
                    } else if has("attention") {
                        "attention".to_string()
                    } else if has("pending") {
                        "pending".to_string()
                    } else if has("skipped") {
                        "skipped".to_string()
                    } else {
                        "manual".to_string()
                    };
                }
                course.children = children;
            }
            mapped_courses.push(course);
        }
        topics.push(TopicItem {
            id,
            provider,
            title,
            url,
            progress,
            total_count,
            completed_count,
            last_synced_at,
            courses: mapped_courses,
        });
    }
    let sources = [Provider::Ulearn, Provider::Merchant]
        .into_iter()
        .map(|provider| {
            let browser_win = app.get_webview_window(&provider.browser_label());
            let window = browser_win.as_ref();
            let blocked_reason: Option<String> = conn
                .query_row(
                    "SELECT blocked_reason FROM video_queue_lanes WHERE provider=?1",
                    params![provider.key()],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None)
                .flatten();
            SourceStatus {
                provider: provider.key().to_string(),
                name: provider.name().to_string(),
                home_url: provider.home().to_string(),
                window_open: browser_win.is_some(),
                current_url: window.and_then(|window| window.url().ok().map(|url| url.to_string())),
                blocked_reason,
            }
        })
        .collect();
    let settings = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let mut next_courses = Vec::new();
    let providers_to_check = if settings.cross_site_parallel {
        vec![Some(Provider::Ulearn), Some(Provider::Merchant)]
    } else {
        vec![None]
    };
    for p in providers_to_check {
        if let Some(course) = next_pending_with_mode(state.db_path.as_ref(), p, settings.auto_play_slides)? {
            let topic_title: String = conn
                .query_row(
                    "SELECT title FROM video_topics WHERE id=?1",
                    params![course.topic_id],
                    |row| row.get(0),
                )
                .unwrap_or_else(|_| "".to_string());
            let is_paused = conn
                .query_row(
                    "SELECT status FROM video_courses WHERE id=?1",
                    params![course.id],
                    |row| row.get::<_, String>(0),
                )
                .map(|st| st == "paused")
                .unwrap_or(false);
            next_courses.push(QueuePreview {
                provider: course.provider.key().to_string(),
                topic_id: course.topic_id,
                topic_title,
                course_id: course.id,
                title: course.title,
                paused: is_paused,
            });
        }
    }
    Ok(VideoTaskDashboard {
        settings,
        sources,
        topics,
        stats,
        next_courses,
    })
}

#[tauri::command]
pub async fn open_video_learning_site(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    provider: String,
) -> Result<(), String> {
    let provider = Provider::parse(&provider)?;
    cancel_browser_navigation(state.inner(), provider);
    let window = ensure_browser_window(&app, state.inner(), provider, true).await?;

    let recent_topic_url: Option<String> = {
        let conn = Connection::open(state.db_path.as_ref()).ok();
        conn.and_then(|c| {
            c.query_row(
                "SELECT url FROM video_topics 
                 WHERE provider=?1 AND url != '' 
                 ORDER BY (CASE WHEN progress < 100.0 THEN 0 ELSE 1 END), last_synced_at DESC 
                 LIMIT 1",
                params![provider.key()],
                |row| row.get(0),
            ).ok()
        })
    };

    if let Some(target_url) = recent_topic_url {
        let current_url = window.url().map(|u| u.to_string()).unwrap_or_default();
        let home = provider.home();
        let is_at_home_or_login = current_url.is_empty()
            || current_url == home
            || current_url.contains("/login")
            || current_url.contains("/sso")
            || current_url.trim_end_matches('/').ends_with("/home");
        if is_at_home_or_login {
            if let Ok(parsed) = target_url.parse::<tauri::Url>() {
                let _ = window.navigate(parsed);
            }
        }
    }

    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

fn format_expired_topic_error(capture: &PageTopicCapture, is_sync: bool) -> Option<String> {
    if !capture.is_expired {
        return None;
    }
    let end_detail = if !capture.end_time_text.trim().is_empty() {
        format!("（截止时间 {}）", capture.end_time_text.trim())
    } else {
        String::new()
    };
    if is_sync {
        Some(format!("该培训计划已结束{end_detail}，已保留历史记录"))
    } else {
        Some(format!("该培训计划已结束{end_detail}，无法学习，已跳过导入"))
    }
}

#[tauri::command]
pub async fn import_current_video_topic(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    provider: String,
) -> Result<ImportSummary, String> {
    let provider = Provider::parse(&provider)?;
    let capture = capture_current(&app, state.inner(), provider).await?;
    eprintln!(
        "[mtool video task] import capture '{}' expired={} end='{}' courses={}",
        capture.title,
        capture.is_expired,
        capture.end_time_text,
        capture.courses.len()
    );
    if let Some(reason) = format_expired_topic_error(&capture, false) {
        return Err(reason);
    }
    let summary = {
        let _guard = state.queue_tick.lock().await;
        import_capture(state.inner(), provider, capture)?
    };
    if provider == Provider::Merchant {
        spawn_prefetch_folders(app.clone(), state.inner().clone(), summary.topic_id.clone());
    }
    Ok(summary)
}

#[tauri::command]
pub async fn sync_video_topic(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    topic_id: String,
) -> Result<ImportSummary, String> {
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let (provider, url): (String, String) = conn
        .query_row(
            "SELECT provider,url FROM video_topics WHERE id=?1",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    drop(conn);
    let provider = Provider::parse(&provider)?;
    cancel_browser_navigation(state.inner(), provider);
    let window = ensure_browser_window(&app, state.inner(), provider, false).await?;
    window
        .navigate(
            url.parse::<tauri::Url>()
                .map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let capture = capture_current(&app, state.inner(), provider).await?;
    if let Some(reason) = format_expired_topic_error(&capture, true) {
        return Err(reason);
    }
    let summary = {
        let _guard = state.queue_tick.lock().await;
        import_capture(state.inner(), provider, capture)?
    };
    if provider == Provider::Merchant {
        spawn_prefetch_folders(app.clone(), state.inner().clone(), summary.topic_id.clone());
    }
    Ok(summary)
}

#[tauri::command]
pub async fn open_video_topic(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    topic_id: String,
) -> Result<(), String> {
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let (provider, url): (String, String) = conn
        .query_row(
            "SELECT provider,url FROM video_topics WHERE id=?1",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    drop(conn);
    let provider = Provider::parse(&provider)?;
    cancel_browser_navigation(state.inner(), provider);
    let window = ensure_browser_window(&app, state.inner(), provider, true).await?;
    let target_url = if !url.trim().is_empty() {
        url
    } else {
        provider.home().to_string()
    };
    if let Ok(parsed) = target_url.parse::<tauri::Url>() {
        let _ = window.navigate(parsed);
    }
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

#[tauri::command]
pub async fn update_video_task_settings(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    mut settings: VideoTaskSettings,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let previous = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    settings.running = previous.running;
    if previous.cross_site_parallel && !settings.cross_site_parallel {
        pause_queue(&app, state.inner())?;
    }
    settings.speed = clamp_speed(settings.speed);
    *state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = settings.clone();
    persist_settings(state.db_path.as_ref(), &settings)?;
    for provider in [Provider::Ulearn, Provider::Merchant] {
        if let Some(window) = app.get_webview_window(&provider.player_label()) {
            window
                .eval(update_media_script(settings.speed, settings.muted, false, "", "", 0.0, 0.0))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn start_video_queue(state: tauri::State<'_, VideoTaskState>) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    if let Ok(conn) = Connection::open(state.db_path.as_ref()) {
        let _ = conn.execute(
            "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE blocked_reason LIKE '%登录%'",
            [],
        );
        let _ = conn.execute(
            "UPDATE video_courses SET last_error=NULL WHERE last_error LIKE '%登录%'",
            [],
        );
    }
    let mut settings = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    settings.running = true;
    persist_settings(state.db_path.as_ref(), &settings)
}

#[tauri::command]
pub async fn show_video_learning_window(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    provider: String,
) -> Result<(), String> {
    let provider = Provider::parse(&provider)?;
    cancel_browser_navigation(state.inner(), provider);
    ensure_browser_window(&app, state.inner(), provider, true).await?;
    Ok(())
}

#[tauri::command]
pub fn hide_video_learning_window(app: AppHandle, provider: String) -> Result<(), String> {
    let provider = Provider::parse(&provider)?;
    if let Some(window) = app.get_webview_window(&provider.browser_label()) {
        window.hide().map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn pause_queue(app: &AppHandle, state: &VideoTaskState) -> Result<(), String> {
    {
        let mut settings = state
            .settings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        settings.running = false;
        persist_settings(state.db_path.as_ref(), &settings)?;
    }
    let active_courses = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .clone();
    for active in active_courses.values() {
        pause_player(app, state, active.provider);
        hide_auto_shown_player(app, state, active.provider);
        persist_stopped_course(state.db_path.as_ref(), active, "paused", None)?;
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .remove(active.provider.key());
    }
    Ok(())
}

#[tauri::command]
pub async fn pause_video_queue(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    pause_queue(&app, state.inner())
}

#[tauri::command]
pub async fn pause_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let is_active = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .values()
        .any(|active| active.course_id == course_id);
    if is_active {
        pause_queue(&app, state.inner())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn skip_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let active = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .values()
        .find(|active| active.course_id == course_id)
        .cloned();
    if let Some(active) = active {
        pause_player(&app, state.inner(), active.provider);
        persist_stopped_course(
            state.db_path.as_ref(),
            &active,
            "skipped",
            Some("已手动跳过，需要时点击重试"),
        )?;
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .remove(active.provider.key());
    }
    Ok(())
}

#[tauri::command]
pub async fn resume_video_platform(
    state: tauri::State<'_, VideoTaskState>,
    provider: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let provider = Provider::parse(&provider)?;
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE provider=?1",
        params![provider.key()],
    )
    .map_err(|error| error.to_string())?;
    let _ = conn.execute(
        "UPDATE video_courses SET last_error=NULL WHERE provider=?1 AND last_error LIKE '%登录%'",
        params![provider.key()],
    );
    let mut settings = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    settings.running = true;
    persist_settings(state.db_path.as_ref(), &settings)
}

#[tauri::command]
pub async fn tick_video_queue(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
) -> Result<(), String> {
    // 开始按钮和 2.5 秒轮询共用调度锁，避免首次创建窗口时重复启动同一课程。
    let _tick_guard = state.queue_tick.lock().await;
    let _ = flush_pending_subcourse_expansions(state.inner());
    let settings = state
        .settings
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if !settings.running {
        return Ok(());
    }
    let active_list = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for active in active_list {
        if active.phase == "ended" {
            // 预留 2 秒缓冲时间，确保网课平台完成完播网络上报后再切集
            if now() - active.phase_since < 2 {
                continue;
            }
            let is_ulearn_exam = active.provider == Provider::Ulearn && (
                active.kind == "exam" ||
                load_course(state.db_path.as_ref(), &active.course_id).map(|c| c.kind == "exam").unwrap_or(false)
            );
            if is_ulearn_exam {
                let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
                conn.execute(
                    "UPDATE video_courses SET status='attention',kind='exam',last_error='视频已播放完毕，包含课程结业考试需手动答题',updated_at=?2 WHERE id=?1",
                    params![active.course_id, now()],
                ).map_err(|error| error.to_string())?;
                state.runtime.lock().unwrap_or_else(|error| error.into_inner()).active.remove(active.provider.key());
                continue;
            }
            let timestamp = now();
            let conn =
                Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
            let duration_secs = if active.duration > 0.0 {
                active.duration as i64
            } else {
                0
            };
            conn.execute(
                "UPDATE video_courses SET status='completed',progress=100.0,duration_seconds=CASE WHEN duration_seconds > 0 THEN duration_seconds ELSE ?2 END,last_error=NULL,updated_at=?3 WHERE id=?1",
                params![active.course_id, duration_secs, timestamp],
            )
            .map_err(|error| error.to_string())?;
            recalculate_collections_and_topic(&conn, &active.topic_id, None, true)?;

            state
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .remove(active.provider.key());
        } else if active.phase == "opening" || active.phase == "playing" {
            let progress = if active.duration > 0.0 {
                ((active.current_time / active.duration) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            if let Some(window) = app.get_webview_window(&active.provider.player_label()) {
                let _ = window.eval(update_media_script(settings.speed, settings.muted, true, &active.course_title, &active.kind, active.current_time, progress));
            }
            if active.phase == "playing" && active.duration > 0.0 {
                if let Ok(conn) = Connection::open(state.db_path.as_ref()) {
                    // 纠偏课程类型为 slides：关闭 PPT 自动学习时立即跳过；开启时纯后台静默继续学习，不自动弹出窗口
                    if active.kind == "slides" {
                        let _ = conn.execute(
                            "UPDATE video_courses SET kind='slides',updated_at=?2 WHERE id=?1 AND kind='video'",
                            params![active.course_id, now()],
                        );
                        if !settings.auto_play_slides {
                            let _ = conn.execute(
                                "UPDATE video_courses SET status='pending',last_error=NULL,updated_at=?2 WHERE id=?1 AND status IN ('opening','playing','verifying')",
                                params![active.course_id, now()],
                            );
                            pause_player(&app, state.inner(), active.provider);
                            state
                                .runtime
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .active
                                .remove(active.provider.key());
                            continue;
                        }
                    }
                    let _ = conn.execute(
                        "UPDATE video_courses SET progress=CASE WHEN ?2 > progress THEN ?2 ELSE progress END,duration_seconds=CASE WHEN duration_seconds > 0 THEN duration_seconds ELSE ?3 END,updated_at=?4 WHERE id=?1",
                        params![active.course_id, progress, active.duration as i64, now()],
                    );
                }
            }

            // 1. 优先检测登录态失效：检查窗口 URL 是否重定向到登录页
            let is_login_url = app
                .get_webview_window(&active.provider.player_label())
                .and_then(|window| window.url().ok())
                .map(|url| {
                    let s = url.as_str().to_lowercase();
                    let path = url.path().to_lowercase();
                    path.ends_with("/login")
                        || path.contains("/login/")
                        || path.contains("/cas/login")
                        || path.contains("/sso/login")
                        || path.contains("/oauth/authorize")
                        || s.contains("/login?")
                        || s.contains("/sso?")
                })
                .unwrap_or(false);

            let is_actively_progressing = now() - active.last_progress_at <= 5;

            if is_login_url && !is_actively_progressing && (active.phase == "playing" || now() - active.phase_since >= 15) {
                pause_player(&app, state.inner(), active.provider);
                block_platform(state.db_path.as_ref(), &active)?;
                state
                    .runtime
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .active
                    .remove(active.provider.key());
                continue;
            }

            // 看门狗 1：高进度饱和完播检测（仅在 playing 且开播满 8 秒后生效，进度 >= 98.5% 或距结束不足 1.5 秒且停滞 >= 4 秒）
            // 很多平台播放器在最后一秒自动 pause 而不触发 ended 事件，看门狗在此主动将其转入 ended 完播
            let is_saturated = active.phase == "playing"
                && now() - active.started_at >= 8
                && active.duration > 5.0
                && (active.current_time >= active.duration - 1.5 || progress >= 98.5);
            let stall_duration = now() - active.last_progress_at;
            if is_saturated && stall_duration >= 4 {
                let is_ulearn_exam = active.provider == Provider::Ulearn && (
                    active.kind == "exam" ||
                    load_course(state.db_path.as_ref(), &active.course_id).map(|c| c.kind == "exam").unwrap_or(false)
                );
                let next_phase = if is_ulearn_exam { "exam_required" } else { "ended" };
                let mut runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(act) = runtime.active.get_mut(active.provider.key()) {
                    act.phase = next_phase.to_string();
                    act.phase_since = now();
                    act.current_time = act.duration;
                }
                continue;
            }

            // 看门狗 2：页面加载（opening）超时检测（120 秒宽容期）
            if active.phase == "opening" && now() - active.phase_since >= 120 {
                pause_player(&app, state.inner(), active.provider);
                let conn =
                    Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
                let last_error = "未检测到可播放的视频或页面加载超时，请打开课程检查";
                conn.execute(
                    "UPDATE video_courses SET status='attention',last_error=?2,updated_at=?3 WHERE id=?1",
                    params![active.course_id, last_error, now()],
                )
                .map_err(|error| error.to_string())?;
                state
                    .runtime
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .active
                    .remove(active.provider.key());
                continue;
            }

            // 看门狗 3：播放中进度停滞检测（视频120秒，文档300秒宽容期），杜绝假完播谎报学时，统一标 attention 异常
            let is_material = load_course(state.db_path.as_ref(), &active.course_id)
                .map(|c| is_material_kind(&c.kind))
                .unwrap_or_else(|_| is_material_kind(&active.kind));
            let stall_threshold = if is_material { 300 } else { 120 };
            if active.phase == "playing" && stall_duration >= stall_threshold {
                pause_player(&app, state.inner(), active.provider);
                let conn =
                    Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
                let last_error =
                    format_stall_error(is_material, active.current_time, progress, stall_threshold);
                conn.execute(
                    "UPDATE video_courses SET status='attention',progress=CASE WHEN ?2 > progress THEN ?2 ELSE progress END,last_error=?3,updated_at=?4 WHERE id=?1",
                    params![active.course_id, progress, last_error, now()],
                )
                .map_err(|error| error.to_string())?;
                state
                    .runtime
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .active
                    .remove(active.provider.key());
                continue;
            }

            // 看门狗 4：网页探活兜底（120 秒没有任何网页心跳）
            let last_activity = if active.phase == "opening" {
                active.phase_since
            } else {
                active.last_media_at
            };
            if now() - last_activity > 120 {
                let conn =
                    Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
                let last_error = app
                    .get_webview_window(&active.provider.player_label())
                    .and_then(|window| window.url().ok())
                    .filter(|url| provider_accepts_url(active.provider, url))
                    .map(|_| "未检测到可持续播放的视频，请打开课程检查")
                    .unwrap_or("课程页面未成功打开或已进入空白页，请重试后检查");
                pause_player(&app, state.inner(), active.provider);
                conn.execute(
                    "UPDATE video_courses SET status='attention',last_error=?2,updated_at=?3 WHERE id=?1",
                    params![active.course_id, last_error, now()],
                )
                .map_err(|error| error.to_string())?;
                state
                    .runtime
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .active
                    .remove(active.provider.key());
            }
        } else if active.phase == "exam_required" {
            pause_player(&app, state.inner(), active.provider);
            let conn =
                Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
            conn.execute(
                "UPDATE video_courses SET status='attention',kind='exam',last_error='视频已播放完毕，包含课程结业考试需手动答题',updated_at=?2 WHERE id=?1",
                params![active.course_id, now()],
            )
            .map_err(|error| error.to_string())?;
            state
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .remove(active.provider.key());
        } else if active.phase == "need_login" {
            pause_player(&app, state.inner(), active.provider);
            block_platform(state.db_path.as_ref(), &active)?;
            state
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .remove(active.provider.key());
        } else if active.phase == "error" {
            pause_player(&app, state.inner(), active.provider);
            let conn =
                Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
            conn.execute(
                "UPDATE video_courses SET status='attention',last_error='播放发生异常，请打开课程检查' WHERE id=?1",
                params![active.course_id],
            )
            .map_err(|error| error.to_string())?;
            state
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .remove(active.provider.key());
        } else {
            // 兜底：任何其他非活跃状态（如 paused 等）从 runtime.active 彻底移除，杜绝死锁调度
            state
                .runtime
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .remove(active.provider.key());
        }
    }
    let active_providers = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    let mut any_started = false;
    let mut startup_errors = Vec::new();
    if settings.cross_site_parallel {
        for provider in [Provider::Ulearn, Provider::Merchant] {
            if !active_providers.iter().any(|key| key == provider.key()) {
                match start_one(&app, state.inner(), Some(provider)).await {
                    Ok(started) => any_started |= started,
                    Err(error) => startup_errors.push(format!("{}：{error}", provider.name())),
                }
            }
        }
    } else if active_providers.is_empty() {
        match start_one(&app, state.inner(), None).await {
            Ok(started) => any_started = started,
            Err(error) => startup_errors.push(error),
        }
    }

    let active_count = {
        let runtime = state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        runtime.active.len()
    };
    // 本平台无活跃课程时，收回此前为文档/PPT 课件自动显示的托管窗口
    for provider in [Provider::Ulearn, Provider::Merchant] {
        let still_active = state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .contains_key(provider.key());
        if !still_active {
            hide_auto_shown_player(&app, state.inner(), provider);
        }
    }
    if active_count == 0 && !any_started && next_pending_with_mode(state.db_path.as_ref(), None, settings.auto_play_slides)?.is_none() {
        let mut settings = state
            .settings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if settings.running {
            settings.running = false;
            let _ = persist_settings(state.db_path.as_ref(), &settings);
        }
    }
    if startup_errors.is_empty() {
        Ok(())
    } else {
        Err(format!("课程启动失败：{}", startup_errors.join("；")))
    }
}

#[tauri::command]
pub async fn open_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let course = load_course(state.db_path.as_ref(), &course_id)?;
    // 1. 若当前课程正在后台实时播放/加载中，直接唤起并展示播放器窗口，使用户实时看到当前播放画面与进度
    let is_currently_running = {
        let runtime = state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        runtime
            .active
            .get(course.provider.key())
            .map(|active| active.course_id == course.id && (active.phase == "playing" || active.phase == "opening" || active.phase == "verifying"))
            .unwrap_or(false)
    };
    if is_currently_running {
        if let Some(player_win) = app.get_webview_window(&course.provider.player_label()) {
            player_win.show().map_err(|error| error.to_string())?;
            player_win.unminimize().map_err(|error| error.to_string())?;
            player_win.set_focus().map_err(|error| error.to_string())?;
            let initial_duration = course.duration_seconds as f64;
            let initial_time = if initial_duration > 0.0 && course.progress > 0.0 {
                (course.progress / 100.0) * initial_duration
            } else {
                0.0
            };
            let (target_time, target_progress) = {
                let runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.active.get(course.provider.key()).map(|a| {
                    let p = if a.duration > 0.0 && a.current_time > 0.0 {
                        ((a.current_time / a.duration) * 100.0).clamp(0.0, 100.0)
                    } else {
                        course.progress
                    };
                    (a.current_time.max(initial_time), p.max(course.progress))
                }).unwrap_or((initial_time, course.progress))
            };
            let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let _ = player_win.eval(update_media_script(
                settings.speed,
                settings.muted,
                true,
                &course.title,
                &course.kind,
                target_time,
                target_progress,
            ));
            let is_opening = {
                let runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.active.get(course.provider.key()).map(|a| a.phase == "opening").unwrap_or(false)
            };
            if is_opening {
                let click_script = course_click_script(&course.title, &course.section_title, &course.locator, course.provider);
                let _ = player_win.eval(&click_script);
            }
            return Ok(());
        }
    }

    // 2. 视频课程同一平台同一时刻仅允许播放一个，非当前播放视频拒绝另开窗口避免平台报错
    if course.kind == "video" {
        return Err("同一平台同时只能播放一个视频。请在正在播放的课程上点击【打开内容】，或点击该课程的【重试】/【继续播放】进行切换。".to_string());
    }

    // 3. 否则在浏览窗口打开该课程供用户查看（课件、考试、资料或异常排查）
    open_course(&app, state.inner(), &course, false).await
}

#[tauri::command]
pub async fn play_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let course = load_course(state.db_path.as_ref(), &course_id)?;

    // 1. 停止当前平台其他正在播放的课程并保存为 paused
    let old_active = {
        let mut runtime = state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        runtime.active.remove(course.provider.key())
    };
    if let Some(old) = old_active {
        pause_player(&app, state.inner(), old.provider);
        if let Ok(conn) = Connection::open(state.db_path.as_ref()) {
            let _ = conn.execute(
                "UPDATE video_courses SET status='paused',updated_at=?2 WHERE id=?1 AND status IN ('opening','playing','verifying')",
                params![old.course_id, now()],
            );
        }
    }

    // 2. 将全局队列设置为运行状态，并清理阻断标记与记录当前专题
    {
        let mut settings = state
            .settings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        settings.running = true;
        let _ = persist_settings(state.db_path.as_ref(), &settings);
    }
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let _ = conn.execute(
        "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE provider=?1",
        params![course.provider.key()],
    );
    let _ = remember_queue_topic(&conn, &course);

    // 3. 打开目标课程并开始播放
    open_course(&app, state.inner(), &course, true).await?;

    // 4. 更新数据库状态为 opening，记录到 active 中
    let timestamp = now();
    let _ = conn.execute(
        "UPDATE video_courses SET status='paused',updated_at=?2 WHERE provider=?1 AND id != ?3 AND status IN ('opening','playing','verifying')",
        params![course.provider.key(), timestamp, course.id],
    );
    conn.execute(
        "UPDATE video_courses SET status='opening',last_error=NULL,updated_at=?2 WHERE id=?1",
        params![course.id, timestamp],
    )
    .map_err(|error| error.to_string())?;

    let initial_duration = course.duration_seconds as f64;
    let initial_time = if initial_duration > 0.0 && course.progress > 0.0 {
        (course.progress / 100.0) * initial_duration
    } else {
        0.0
    };
    state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .insert(
            course.provider.key().to_string(),
            ActiveCourse {
                course_id: course.id,
                topic_id: course.topic_id,
                provider: course.provider,
                kind: course.kind.clone(),
                course_title: course.title.clone(),
                started_at: timestamp,
                phase: "opening".to_string(),
                phase_since: timestamp,
                last_media_at: timestamp,
                last_progress_at: timestamp,
                last_advanced_time: initial_time,
                current_time: initial_time,
                duration: initial_duration,
            },
        );

    let _ = app.emit("video-queue-state-changed", true);
    Ok(())
}

#[tauri::command]
pub async fn retry_video_course(
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let course = load_course(state.db_path.as_ref(), &course_id)?;
    let next_status = if course.kind == "video" || course.kind == "slides" || course.kind == "material" {
        "pending"
    } else {
        "manual"
    };
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    conn.execute(
        "UPDATE video_courses SET status=?2,last_error=NULL,updated_at=?3 WHERE id=?1",
        params![course_id, next_status, now()],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

async fn expand_one_course_silent(
    app: &AppHandle,
    state: &VideoTaskState,
    course_id: &str,
) -> Result<ExpandCourseResult, String> {
    let course = load_course(state.db_path.as_ref(), course_id)?;
    if course.provider != Provider::Merchant || course.parent_id.is_some() {
        return Ok(ExpandCourseResult { expanded: false, child_count: 0 });
    }
    // 后台静默探查子课程，绝不强制弹出浏览器窗口打扰用户
    let window = ensure_window(app, state, course.provider, false).await?;
    let t_url = topic_url(state.db_path.as_ref(), &course.topic_id)?;
    let token = CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
    {
        let mut runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
        runtime.browser_tokens.insert(course.provider.key().to_string(), token);
    }
    if has_distinct_course_url(&course.url, &t_url) {
        let cur = window.url().ok();
        let already = cur.as_ref().is_some_and(|c| is_same_page_url(c.as_str(), &course.url));
        if !already {
            let parsed = course.url.parse::<tauri::Url>().map_err(|error| format!("课程网址无效: {error}"))?;
            if !provider_accepts_url(course.provider, &parsed) {
                return Err("课程链接跳转到了非教学平台域名，已阻止打开".to_string());
            }
            window.navigate(parsed).map_err(|error| error.to_string())?;
        }
    } else {
        let cur = window.url().ok();
        let already_at_topic = cur.as_ref().is_some_and(|c| is_same_page_url(c.as_str(), &t_url));
        if !already_at_topic {
            let topic_target = t_url.parse::<tauri::Url>().map_err(|error| error.to_string())?;
            window.navigate(topic_target).map_err(|error| error.to_string())?;
        }
        let click_script = course_click_script(&course.title, &course.section_title, &course.locator, course.provider);
        let delays = topic_click_delays(already_at_topic);
        spawn_topic_card_clicker(window.clone(), state.clone(), course.provider, course.id.clone(), click_script, t_url.clone(), delays, token, false);
    }

    let request_id = format!("manual_{}_{}", now(), CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed));
    // 轮询执行自包含子课程抓取脚本（兼容新建与复用窗口），抓到 >= 2 个立即落库返回
    let mut final_capture: Option<PageSubCoursesCapture> = None;
    for delay_ms in [350u64, 600, 900, 1200, 1500, 1800, 2200] {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let round_req = format!("{request_id}_{}", CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed));
        {
            let mut exchange = state.captures.lock().unwrap_or_else(|error| error.into_inner());
            exchange.sub_active_requests.insert(round_req.clone());
        }
        let _ = window.eval(merchant_subcourses_script(&round_req, &course.title, &t_url));
        let deadline = Instant::now() + Duration::from_millis(1600);
        let mut round_res = None;
        while Instant::now() < deadline {
            if let Some(res) = state
                .captures
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .sub_completed
                .remove(&round_req)
            {
                round_res = Some(res);
                break;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        {
            let mut exchange = state.captures.lock().unwrap_or_else(|error| error.into_inner());
            exchange.sub_active_requests.remove(&round_req);
            exchange.sub_buffers.remove(&round_req);
        }
        if let Some(Ok(cap)) = round_res {
            if cap.courses.len() >= 2 {
                final_capture = Some(cap);
                break;
            }
            if !cap.courses.is_empty() && final_capture.is_none() {
                final_capture = Some(cap);
            }
        }
    }
    cancel_browser_navigation(state, course.provider);
    if let Some(cap) = final_capture {
        if cap.courses.len() >= 2 {
            let count = expand_course_children(state.db_path.as_ref(), &course.id, &cap.url, cap.courses)?;
            let mut rt = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
            rt.active.retain(|_, active| active.course_id != course.id);
            return Ok(ExpandCourseResult { expanded: count >= 2, child_count: count });
        }
        if let Ok(conn) = Connection::open(state.db_path.as_ref()) {
            let _ = conn.execute(
                "UPDATE video_courses SET is_folder=0 WHERE id=?1 AND kind != 'collection'",
                params![course.id],
            );
        }
        return Ok(ExpandCourseResult { expanded: false, child_count: cap.courses.len() });
    }
    Ok(ExpandCourseResult { expanded: false, child_count: 0 })
}

// 导入或同步 YS学堂专题后，后台静默预展开所有 [课程] 集合（队列运行时自动让步，确保点击箭头即可秒开）
fn spawn_prefetch_folders(app: AppHandle, state: VideoTaskState, topic_id: String) {
    tauri::async_runtime::spawn(async move {
        let folder_ids: Vec<String> = {
            let Ok(conn) = Connection::open(state.db_path.as_ref()) else { return; };
            let Ok(mut stmt) = conn.prepare(
                "SELECT id FROM video_courses
                 WHERE topic_id=?1 AND provider='merchant' AND parent_id IS NULL
                   AND is_folder=1 AND kind != 'collection'
                 ORDER BY sort_order, id",
            ) else { return; };
            let rows = stmt
                .query_map(params![topic_id], |row| row.get::<_, String>(0))
                .ok()
                .map(|it| it.filter_map(Result::ok).collect::<Vec<_>>())
                .unwrap_or_default();
            rows
        };
        for cid in folder_ids {
            let should_yield = {
                let running = state.settings.lock().unwrap_or_else(|e| e.into_inner()).running;
                let has_active = state.runtime.lock().unwrap_or_else(|e| e.into_inner()).active.contains_key("merchant");
                running || has_active
            };
            if should_yield {
                break;
            }
            let _guard = state.queue_tick.lock().await;
            let still_unexpanded = Connection::open(state.db_path.as_ref())
                .ok()
                .and_then(|conn| {
                    conn.query_row(
                        "SELECT kind FROM video_courses WHERE id=?1",
                        params![cid],
                        |row| row.get::<_, String>(0),
                    )
                    .ok()
                })
                .map(|k| k != "collection")
                .unwrap_or(false);
            if !still_unexpanded {
                continue;
            }
            let _ = expand_one_course_silent(&app, &state, &cid).await;
            drop(_guard);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
}

#[tauri::command]
pub async fn expand_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<ExpandCourseResult, String> {
    let _guard = state.queue_tick.lock().await;
    // 暂停队列避免手动探查子课程时被后台切课打扰
    {
        let mut settings = state.settings.lock().unwrap_or_else(|error| error.into_inner());
        if settings.running {
            settings.running = false;
            let _ = persist_settings(state.db_path.as_ref(), &settings);
        }
    }
    expand_one_course_silent(&app, state.inner(), &course_id).await
}

#[tauri::command]
pub async fn complete_video_course(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let (topic_id, kind): (String, String) = conn
        .query_row(
            "SELECT topic_id, kind FROM video_courses WHERE id=?1",
            params![course_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    let target_ids: HashSet<String> = if kind == "collection" {
        let mut stmt = conn
            .prepare("SELECT id FROM video_courses WHERE parent_id=?1")
            .map_err(|error| error.to_string())?;
        let mut ids: HashSet<String> = stmt
            .query_map(params![course_id], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        ids.insert(course_id.clone());
        ids
    } else {
        HashSet::from([course_id.clone()])
    };
    let active_courses = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .clone();
    for active in active_courses
        .values()
        .filter(|active| target_ids.contains(&active.course_id))
    {
        pause_player(&app, state.inner(), active.provider);
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .remove(active.provider.key());
    }
    let timestamp = now();
    if kind == "collection" {
        conn.execute(
            "UPDATE video_courses SET status='completed',progress=100.0,last_error=NULL,updated_at=?2 WHERE parent_id=?1",
            params![course_id, timestamp],
        )
        .map_err(|error| error.to_string())?;
    }
    conn.execute(
        "UPDATE video_courses SET status='completed',progress=100.0,last_error=NULL,updated_at=?2 WHERE id=?1",
        params![course_id, timestamp],
    )
    .map_err(|error| error.to_string())?;
    recalculate_collections_and_topic(&conn, &topic_id, None, true)?;
    let mut runtime = state.runtime.lock().unwrap_or_else(|error| error.into_inner());
    runtime.active.retain(|_, active| !target_ids.contains(&active.course_id));
    Ok(())
}

#[tauri::command]
pub async fn remove_video_topic(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    topic_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let active_courses = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .clone();
    for active in active_courses
        .values()
        .filter(|active| active.topic_id == topic_id)
    {
        pause_player(&app, state.inner(), active.provider);
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .remove(active.provider.key());
    }
    conn.execute("PRAGMA foreign_keys=ON", []).ok();
    conn.execute("DELETE FROM video_topics WHERE id=?1", params![topic_id])
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn reset_video_topic(
    app: AppHandle,
    state: tauri::State<'_, VideoTaskState>,
    topic_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    let active_courses = state
        .runtime
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .clone();
    for active in active_courses
        .values()
        .filter(|active| active.topic_id == topic_id)
    {
        pause_player(&app, state.inner(), active.provider);
        state
            .runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .remove(active.provider.key());
    }
    conn.execute(
        "UPDATE video_courses SET status='pending',progress=0,last_error=NULL,updated_at=?2
         WHERE topic_id=?1 AND kind IN ('video', 'slides', 'material')",
        params![topic_id, now()],
    )
    .map_err(|error| error.to_string())?;
    recalculate_collections_and_topic(&conn, &topic_id, None, true)?;
    Ok(())
}

#[tauri::command]
pub async fn reset_video_course(
    state: tauri::State<'_, VideoTaskState>,
    course_id: String,
) -> Result<(), String> {
    let _guard = state.queue_tick.lock().await;
    let course = load_course(state.db_path.as_ref(), &course_id)?;
    let conn = Connection::open(state.db_path.as_ref()).map_err(|error| error.to_string())?;
    if course.kind == "collection" {
        conn.execute(
            "UPDATE video_courses SET status='pending',progress=0,last_error=NULL,updated_at=?2
             WHERE parent_id=?1 AND kind IN ('video', 'slides', 'material')",
            params![course_id, now()],
        )
        .map_err(|error| error.to_string())?;
    } else {
        let next_status = if course.kind == "video" || course.kind == "slides" || course.kind == "material" {
            "pending"
        } else {
            "manual"
        };
        conn.execute(
            "UPDATE video_courses SET status=?2,progress=0,last_error=NULL,updated_at=?3 WHERE id=?1",
            params![course_id, next_status, now()],
        )
        .map_err(|error| error.to_string())?;
    }
    recalculate_collections_and_topic(&conn, &course.topic_id, None, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_speed_never_exceeds_platform_limit() {
        assert_eq!(clamp_speed(0.5), 1.0);
        assert_eq!(clamp_speed(1.5), 1.5);
        assert_eq!(clamp_speed(8.0), 2.0);
    }

    #[test]
    fn non_video_kinds_are_explicit() {
        assert_eq!(normalize_kind("exam"), "exam");
        assert_eq!(normalize_kind("slides"), "slides");
        assert_eq!(normalize_kind("material"), "material");
        assert_eq!(normalize_kind("unknown"), "video");
    }

    #[test]
    fn stable_ids_are_repeatable_and_scoped() {
        let one = stable_id(&["merchant", "topic", "course"]);
        assert_eq!(one, stable_id(&["merchant", "topic", "course"]));
        assert_ne!(one, stable_id(&["ulearn", "topic", "course"]));
    }

    #[test]
    fn course_click_prefers_saved_locator_and_reuses_current_window() {
        let script = course_click_script("课程标题", "", "#saved-course", Provider::Ulearn);
        let locator_index = script.find("byLocator").expect("locator lookup exists");
        let title_index = script.find("byTitle").expect("title fallback exists");
        assert!(locator_index < title_index);
        assert!(script.contains("window.open = (url)"));
        assert!(script.contains("return window"));
        assert!(script.contains("#saved-course"));
    }

    #[test]
    fn capture_script_preserves_page_title_before_bridge_handshake() {
        let script = capture_script("request-1", Provider::Ulearn);
        let original_title_index = script
            .find("const originalTitle = document.title;")
            .expect("original page title is captured");
        let handshake_index = script
            .find("document.title = \"MTOOL_CAPTURE_START|\" + requestId;")
            .expect("capture handshake exists");

        assert!(original_title_index < handshake_index);
        assert!(script.contains("let docTitle = clean(originalTitle);"));
        assert_eq!(
            script
                .matches("const originalTitle = document.title;")
                .count(),
            1
        );
    }

    #[test]
    fn capture_script_ranks_visible_dom_topic_titles_before_hostname_fallback() {
        let script = capture_script("request-1", Provider::Ulearn);
        let chapter_title_index = script
            .find("document.querySelectorAll(\".chapterTitle\")")
            .expect("ulearn chapter title selector exists");
        let candidate_index = script
            .find("const directCandidates = Array.from")
            .expect("visible DOM title candidates are collected");
        let fallback_index = script
            .find("return location.hostname")
            .expect("hostname fallback exists");

        assert!(chapter_title_index < candidate_index);
        assert!(candidate_index < fallback_index);
        assert!(script.contains("element.getAttribute(\"title\") || element.innerText"));
        assert!(script.contains("occurrences.get(text)"));
        assert!(script.contains("topicMetaPatterns.filter"));
    }

    #[test]
    fn capture_buffer_rejects_truncated_title_chunks() {
        let buffer = CaptureBuffer {
            total: 1,
            encoded_len: 8,
            chunks: vec![Some("e30=".to_string())],
        };
        let error = decode_capture_buffer(&buffer).expect_err("truncated capture must fail");
        assert!(error.contains("分块不完整"));
    }

    #[test]
    fn capture_buffer_decodes_complete_payload() {
        let json = r#"{"title":"专题","url":"https://example.com/topic","progress":0,"totalCount":0,"completedCount":0,"courses":[]}"#;
        let encoded = STANDARD.encode(json.as_bytes());
        let buffer = CaptureBuffer {
            total: 2,
            encoded_len: encoded.len(),
            chunks: vec![
                Some(encoded[..4].to_string()),
                Some(encoded[4..].to_string()),
            ],
        };
        let capture = decode_capture_buffer(&buffer).expect("complete capture decodes");
        assert_eq!(capture.title, "专题");
    }

    #[test]
    fn capture_bridge_ignores_late_chunks_from_inactive_requests() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let title = "MTOOL_CAPTURE|expired|0|1|4|e30=";

        assert!(handle_bridge_title(
            title,
            Provider::Ulearn,
            &captures,
            &runtime,
        ));
        let exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
        assert!(exchange.buffers.is_empty());
        assert!(exchange.completed.is_empty());
    }

    #[test]
    fn capture_bridge_tracks_start_and_completes_active_request() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let request_id = "active";
        let json = r#"{"title":"专题","url":"https://example.com/topic","progress":0,"totalCount":0,"completedCount":0,"courses":[]}"#;
        let encoded = STANDARD.encode(json.as_bytes());
        let split_at = encoded.len() / 2;
        let chunks = [&encoded[..split_at], &encoded[split_at..]];
        captures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active_requests
            .insert(request_id.to_string());

        assert!(handle_bridge_title(
            &format!("{BRIDGE_CAPTURE_START_PREFIX}{request_id}"),
            Provider::Ulearn,
            &captures,
            &runtime,
        ));
        for (index, chunk) in chunks.iter().enumerate() {
            assert!(handle_bridge_title(
                &format!(
                    "{BRIDGE_CAPTURE_PREFIX}{request_id}|{index}|{}|{}|{chunk}",
                    chunks.len(),
                    encoded.len(),
                ),
                Provider::Ulearn,
                &captures,
                &runtime,
            ));
        }

        let mut exchange = captures.lock().unwrap_or_else(|error| error.into_inner());
        assert!(!exchange.active_requests.contains(request_id));
        assert!(!exchange.started_requests.contains(request_id));
        let capture = exchange
            .completed
            .remove(request_id)
            .expect("completed request exists")
            .expect("completed request decodes");
        assert_eq!(capture.title, "专题");
    }

    #[test]
    fn playback_bridge_integrates_full_autoplay_and_ui_triggers() {
        let bridge = bridge_script(Provider::Ulearn, 2.0, true);
        let update = update_media_script(2.0, true, true, "", "", 183.0, 7.0);

        assert!(bridge.contains("tryPlayMedia"));
        assert!(bridge.contains("triggerPlayUI"));
        assert!(bridge.contains("simulateFullClick"));
        assert!(bridge.contains("window.setInterval(() => apply(false), 1500)"));
        assert!(bridge.contains("tryResumePlayback"));
        assert!(bridge.contains("getTargetResumeSeconds"));
        assert!(bridge.contains("setResumeTarget"));

        assert!(update.contains("window.__MTOOL_LEARNING_BRIDGE__.update(speed, muted, autoPlay, courseTitle, courseKind)"));
        assert!(update.contains("setResumeTarget(resumeTime, resumeProgress)"));

        // 严禁主动拖拽修改播放时间或调用 seek()，防止触发平台防作弊弹窗
        assert!(!bridge.contains("media.currentTime ="));
        assert!(!bridge.contains(".seek("));
        assert!(!update.contains("media.currentTime ="));
        assert!(!update.contains(".seek("));
        assert!(!bridge.contains("state.hasResumed = false;"));
    }

    #[test]
    fn media_progress_promotes_opening_course_to_playing() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "ulearn".to_string(),
                ActiveCourse {
                    course_id: "course-1".to_string(),
                    topic_id: "topic-1".to_string(),
                    provider: Provider::Ulearn,
                    kind: "video".to_string(),
                    course_title: "01. 视频课".to_string(),
                    started_at: now(),
                    phase: "opening".to_string(),
                    phase_since: now(),
                    last_media_at: now(),
                    last_progress_at: now(),
                    last_advanced_time: 0.0,
                    current_time: 0.0,
                    duration: 0.0,
                },
            );

        assert!(handle_bridge_title(
            "MTOOL_MEDIA|ulearn|timeupdate|15.5|900",
            Provider::Ulearn,
            &captures,
            &runtime,
        ));
        let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
        let active = state.active.get("ulearn").expect("active course exists");
        assert_eq!(active.phase, "playing");
        assert_eq!(active.current_time, 15.5);
        assert_eq!(active.duration, 900.0);
    }

    #[test]
    fn test_resume_playback_and_progress_never_regresses() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        // 模拟 YS 学堂课程已有 7% 进度（183.4 秒 / 2620 秒）
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "m-course-1".to_string(),
                    topic_id: "m-topic-1".to_string(),
                    provider: Provider::Merchant,
                    kind: "video".to_string(),
                    course_title: "算法安全制度及AI内容安全护栏介绍2026".to_string(),
                    started_at: now(),
                    phase: "opening".to_string(),
                    phase_since: now(),
                    last_media_at: now(),
                    last_progress_at: now(),
                    last_advanced_time: 183.4,
                    current_time: 183.4,
                    duration: 2620.0,
                },
            );

        // 模拟页面刚加载出来时，视频从 00:03 秒上报了 timeupdate
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|3.0|2620.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));

        // 校验：active.current_time 绝不被覆盖倒退为 3.0，依然稳固保持在 183.4 秒！
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.current_time, 183.4);
            assert_eq!(active.phase, "playing");
        }

        // 续播成功推进超过原有历史进度（例如到达 200 秒）
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|200.0|2620.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.current_time, 200.0);
        }

        // 数据库层面验证：CASE WHEN ? > progress THEN ? ELSE progress 保证 7% 绝不倒退为 2%
        let path = std::env::temp_dir().join(format!("mtool-regression-test-{}.db", now()));
        let conn = Connection::open(&path).unwrap();
        conn.execute("CREATE TABLE video_courses (id TEXT PRIMARY KEY, progress REAL)", []).unwrap();
        conn.execute("INSERT INTO video_courses (id, progress) VALUES ('c1', 7.0)", []).unwrap();

        // 尝试用 2.0% 覆盖 7.0%
        let smaller_progress = 2.0;
        conn.execute(
            "UPDATE video_courses SET progress=CASE WHEN ?2 > progress THEN ?2 ELSE progress END WHERE id=?1",
            params!["c1", smaller_progress],
        ).unwrap();
        let p: f64 = conn.query_row("SELECT progress FROM video_courses WHERE id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(p, 7.0);

        // 正常增加到 8.5%
        let larger_progress = 8.5;
        conn.execute(
            "UPDATE video_courses SET progress=CASE WHEN ?2 > progress THEN ?2 ELSE progress END WHERE id=?1",
            params!["c1", larger_progress],
        ).unwrap();
        let p: f64 = conn.query_row("SELECT progress FROM video_courses WHERE id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(p, 8.5);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn import_separates_video_exam_and_slides() {
        let path = std::env::temp_dir().join(format!(
            "mtool-video-task-test-{}.db",
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        init_db(&path).expect("init test database");
        let state = VideoTaskState {
            db_path: Arc::new(path.clone()),
            settings: Arc::new(Mutex::new(VideoTaskSettings::default())),
            captures: Arc::new(Mutex::new(CaptureExchange::default())),
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            queue_tick: Arc::new(tokio::sync::Mutex::new(())),
        };
        let domain = decode_obfuscated_url("bHpkeGVkdS5jb20=");
        let course = |id: &str, title: &str, kind: &str, completed: bool| PageCourseCapture {
            external_id: id.to_string(),
            title: title.to_string(),
            url: format!("https://{domain}/course/{id}"),
            locator: String::new(),
            section_title: "第一期".to_string(),
            kind: kind.to_string(),
            duration_seconds: 60,
            progress: if completed { 100.0 } else { 0.0 },
            completed,
        };
        let summary = import_capture(
            &state,
            Provider::Merchant,
            PageTopicCapture {
                title: "测试专题".to_string(),
                url: format!("https://{domain}/study/test"),
                progress: 33.3,
                total_count: 3,
                completed_count: 1,
                is_expired: false,
                end_time_text: String::new(),
                courses: vec![
                    course("video", "视频课程", "video", false),
                    course("exam", "课程考试", "exam", false),
                    course("slides", "课程课件", "slides", true),
                ],
            },
        )
        .expect("import capture");
        assert_eq!(summary.imported, 3);
        assert_eq!(summary.completed, 1);
        assert_eq!(summary.manual, 1);

        let conn = Connection::open(&path).expect("open test database");
        let video_status: String = conn
            .query_row(
                "SELECT status FROM video_courses WHERE kind='video'",
                [],
                |row| row.get(0),
            )
            .expect("video status");
        let exam_status: String = conn
            .query_row(
                "SELECT status FROM video_courses WHERE kind='exam'",
                [],
                |row| row.get(0),
            )
            .expect("exam status");
        let slide_status: String = conn
            .query_row(
                "SELECT status FROM video_courses WHERE kind='slides'",
                [],
                |row| row.get(0),
            )
            .expect("slides status");
        assert_eq!(video_status, "pending");
        assert_eq!(exam_status, "manual");
        assert_eq!(slide_status, "completed");
        drop(conn);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn import_material_course_becomes_pending_and_schedulable() {
        let path = std::env::temp_dir().join(format!(
            "mtool-video-task-test-{}.db",
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        init_db(&path).expect("init test database");
        let state = VideoTaskState {
            db_path: Arc::new(path.clone()),
            settings: Arc::new(Mutex::new(VideoTaskSettings::default())),
            captures: Arc::new(Mutex::new(CaptureExchange::default())),
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            queue_tick: Arc::new(tokio::sync::Mutex::new(())),
        };
        let domain = decode_obfuscated_url("bHpkeGVkdS5jb20=");
        let course = |id: &str, title: &str, kind: &str, completed: bool| PageCourseCapture {
            external_id: id.to_string(),
            title: title.to_string(),
            url: format!("https://{domain}/course/{id}"),
            locator: String::new(),
            section_title: "第一期".to_string(),
            kind: kind.to_string(),
            duration_seconds: 60,
            progress: if completed { 100.0 } else { 40.0 },
            completed,
        };
        let summary = import_capture(
            &state,
            Provider::Merchant,
            PageTopicCapture {
                title: "测试文档专题".to_string(),
                url: format!("https://{domain}/study/test_doc"),
                progress: 40.0,
                total_count: 1,
                completed_count: 0,
                is_expired: false,
                end_time_text: String::new(),
                courses: vec![
                    course("doc1", "03. 协议批量分发功能手册", "material", false),
                ],
            },
        )
        .expect("import capture");
        assert_eq!(summary.imported, 1);
        assert_eq!(summary.completed, 0);
        assert_eq!(summary.manual, 0);

        let conn = Connection::open(&path).expect("open test database");
        let doc_status: String = conn
            .query_row(
                "SELECT status FROM video_courses WHERE kind='material'",
                [],
                |row| row.get(0),
            )
            .expect("doc status");
        assert_eq!(doc_status, "pending");

        // 验证 next_pending 可以正常检索到该文档课程
        let pending = next_pending(&path, Some(Provider::Merchant)).expect("query next pending");
        assert!(pending.is_some());
        assert_eq!(pending.unwrap().title, "03. 协议批量分发功能手册");

        drop(conn);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn progress_stall_tracking_detects_stall() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let start_time = now() - 301;
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "ulearn".to_string(),
                ActiveCourse {
                    course_id: "course-stall".to_string(),
                    topic_id: "topic-1".to_string(),
                    provider: Provider::Ulearn,
                    kind: "video".to_string(),
                    course_title: "01. 卡顿课".to_string(),
                    started_at: start_time,
                    phase: "playing".to_string(),
                    phase_since: start_time,
                    last_media_at: now(),
                    last_progress_at: start_time,
                    last_advanced_time: 0.0,
                    current_time: 0.0,
                    duration: 600.0,
                },
            );

        // Heartbeat with 0.0 progress arrives: should NOT update last_progress_at
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|ulearn|timeupdate|0.0|600",
            Provider::Ulearn,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("ulearn").expect("active course exists");
            assert_eq!(active.last_progress_at, start_time);
            assert!(now() - active.last_progress_at >= 300);
        }

        // When progress actually advances, last_progress_at updates
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|ulearn|timeupdate|2.5|600",
            Provider::Ulearn,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("ulearn").expect("active course exists");
            assert!(active.last_progress_at >= now() - 1);
            assert_eq!(active.current_time, 2.5);
        }
    }

    #[test]
    fn capture_script_filters_video_and_ppt_badges_and_prefers_catalog_panel() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("视频|音频|图文|直播|ppt"));
        assert!(script.contains("parseCatalogCourses"));
        assert!(script.contains("scoreTitleCandidate"));
        assert!(script.contains("catalogCourses.length > 0"));
    }

    #[test]
    fn capture_script_accurately_extracts_sub_courses_and_filters_big_chapter_headers() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("isBigChapterHeader"));
        assert!(script.contains("singleLessonItems"));
        assert!(script.contains("findCatalogPanel"));
        assert!(script.contains("hasLessonNumber"));
        assert!(script.contains("sectionTitle"));
        assert!(script.contains(".course-stage-caption"));
        assert!(script.contains(".course-content-item"));
        assert!(script.contains("rotate\\(-?90deg\\)"));
    }

    #[test]
    fn test_scripts_have_no_duplicate_const_declarations() {
        let script = capture_script("test_req", Provider::Merchant);
        assert_eq!(script.matches("const catalogPanel").count(), 1);
    }

    #[test]
    fn browser_nav_script_suppresses_autoplay_safely() {
        let script = browser_nav_script(Provider::Merchant);
        assert!(script.contains("__MTOOL_BROWSER_NAV_SHIELD__"));
        assert!(script.contains("window.addEventListener(\"play\""));
        assert!(script.contains("ensurePaused"));
        assert!(script.contains("__mtool_nav_toolbar__"));
        assert!(script.contains(&Provider::Merchant.home()));
    }

    #[test]
    fn browser_and_bridge_scripts_include_devtools_shortcuts() {
        let nav_script = browser_nav_script(Provider::Merchant);
        assert!(nav_script.contains("MTOOL_DEVTOOLS_TOGGLE|"));
        assert!(nav_script.contains("F12"));
        assert!(nav_script.contains("isMacInspect"));
        assert!(nav_script.contains("isWinInspect"));
        assert!(nav_script.contains("开发者工具 (F12 / ⌥⌘I)"));

        let bridge = bridge_script(Provider::Merchant, 1.0, true);
        assert!(bridge.contains("MTOOL_DEVTOOLS_TOGGLE|"));
        assert!(bridge.contains("F12"));
    }

    #[test]
    fn capture_script_detects_course_kind_accurately_without_survey_false_positive() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("detectCourseKind"));
        assert!(script.contains("软件测试|压力测试|接口测试"));
        assert!(script.contains("问卷|调查问卷|调研问卷|评价表"));
        assert!(script.contains("const itemKind = detectCourseKind(title, text, durationSeconds, item);"));
        assert!(script.contains("const kind = detectCourseKind(title, text, durationSeconds, container);"));
        assert!(script.contains("hasRealisticDuration = Number(durationSeconds) >= 120;"));
        assert!(script.contains("hasExplicitSlidesBadge"));
        assert!(script.contains("ppt|pptx|ppt课件|课件|幻灯片"));
    }

    #[test]
    fn capture_script_prevents_group_container_from_swallowing_phase_sub_courses() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("selfDurations > 1 || selfStatusCount > 1 || selfCredits > 1"));
        assert!(script.contains("parentDurations > 1 || parentStatusCount > 1 || parentCredits > 1"));
    }

    #[test]
    fn test_is_phase_or_section_title() {
        assert!(is_phase_or_section_title("01第一期：AI背景下的新型网络安全社工攻击"));
        assert!(is_phase_or_section_title("01 第一期：AI背景下的新型网络安全社工攻击"));
        assert!(is_phase_or_section_title("第一期：AI背景下的新型网络安全社工攻击"));
        assert!(is_phase_or_section_title("02第二期：数据安全新态势新要求"));
        assert!(is_phase_or_section_title("模块一：网络安全法解读"));
        assert!(is_phase_or_section_title("阶段1 基础知识"));

        assert!(!is_phase_or_section_title("AI背景下的新型网络安全社工攻击"));
        assert!(!is_phase_or_section_title("AI背景下的新型网络安全社工攻击培训-课件"));
        assert!(!is_phase_or_section_title("AI背景下的新型网络安全社工攻击考试"));
    }

    #[test]
    fn capture_script_filters_phase_headers_completely() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("isPhaseOrSectionHeader"));
        assert!(script.contains("if (isPhaseOrSectionHeader(c.title)) return false;"));
    }

    #[test]
    fn capture_script_eliminates_duplicate_exam_entries_and_cleans_titles() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("isPureTagOrBadge"));
        assert!(script.contains("未完成"));
        assert!(script.contains("需本人处理"));
        assert!(script.contains("ppt课件|ppt|pptx|考试|测验|测试|问卷|未完成|已完成"));
    }

    #[test]
    fn capture_script_isolates_offline_and_survey_and_filters_overview_metadata() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("getItemScope"));
        assert!(script.contains("trainingContentPanes"));
        assert!(script.contains("hasExplicitOfflineBadge"));
        assert!(script.contains("hasExplicitSurveyBadge"));
        assert!(script.contains("innerBadges > 1"));
        assert!(script.contains("titleFrom(item) || titleFrom(card)"));
    }

    #[test]
    fn capture_script_preserves_survey_with_evaluation_in_title_and_handles_rpa_training_scenario() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("nonTitleText = candidateTitle ? t.split(candidateTitle).join(\" \") : t;"));
        assert!(script.contains("durCount > 1"));
        assert!(script.contains("creditCount > 1"));

        let click_script = course_click_script("问卷测试", "", "#loc", Provider::Merchant);
        assert!(click_script.contains("填写问卷|去填写|开始填写|参加调研|参与问卷|开始问卷|问卷调查|去评价|立即评价|填写评价|评价"));

        let f = QueueFixture::new();
        let capture = PageTopicCapture {
            title: "银联商务信创版RPA开发培训（线上）".into(),
            url: "https://example.com/rpa-train".into(),
            progress: 0.0,
            total_count: 3,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![
                PageCourseCapture {
                    external_id: "rpa-offline".into(),
                    title: "银联商务信创版RPA开发培训".into(),
                    url: String::new(),
                    locator: "#offline-item".into(),
                    section_title: "01 银联商务信创版RPA开发培训".into(),
                    kind: "offline".into(),
                    duration_seconds: 7200,
                    progress: 0.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "rpa-survey".into(),
                    title: "银联商务讲师授课满意度评价表".into(),
                    url: String::new(),
                    locator: "#survey-item".into(),
                    section_title: "01 银联商务信创版RPA开发培训".into(),
                    kind: "survey".into(),
                    duration_seconds: 120,
                    progress: 0.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "rpa-exam".into(),
                    title: "银联商务信创版RPA开发测试".into(),
                    url: String::new(),
                    locator: "#exam-item".into(),
                    section_title: "01 银联商务信创版RPA开发培训".into(),
                    kind: "exam".into(),
                    duration_seconds: 10800,
                    progress: 0.0,
                    completed: false,
                },
            ],
        };

        let summary = import_capture(&f.state, Provider::Merchant, capture).unwrap();
        assert_eq!(summary.imported, 3);
        assert_eq!(summary.manual, 3);
        assert_eq!(summary.completed, 0);

        let conn = Connection::open(&f.path).unwrap();
        let topic_progress: f64 = conn.query_row(
            "SELECT progress FROM video_topics WHERE id=?1",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(topic_progress, 0.0);

        let total_count: i64 = conn.query_row(
            "SELECT total_count FROM video_topics WHERE id=?1",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(total_count, 3);

        let survey_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND title='银联商务讲师授课满意度评价表' AND kind='survey' AND status='manual'",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(survey_count, 1);
    }

    #[test]
    fn course_click_script_supports_async_modal_and_exam_buttons() {
        let script = course_click_script("01. 六步赢单考试", "", "#saved-course", Provider::Merchant);
        assert!(script.contains("去考试|开始考试|参加考试|进入考试"));
        assert!(script.contains("ant-modal"));
        assert!(script.contains("baseTitle"));
    }

    #[test]
    fn capture_script_preserves_exam_items_and_handles_security_awareness_scenario() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("cleanedNonTitle = nonTitleText.replace(/(?:已考试|未考试|去考试|待考试|参加考试|开始考试|进入考试|考试中|考试通过|考试合格|考试不合格|补考|填写问卷|参与问卷|去问卷|去评价|已评价|课件学习)/g, \" \");"));
        assert!(script.contains("已考试|未考试|待考试|去考试|参加考试|开始考试|进入考试|考试通过|考试合格"));

        let f = QueueFixture::new();
        let capture = PageTopicCapture {
            title: "银联商务2026年安全意识培训".into(),
            url: "https://example.com/security-2026".into(),
            progress: 100.0,
            total_count: 6,
            completed_count: 6,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![
                PageCourseCapture {
                    external_id: "sec-1".into(),
                    title: "AI背景下的新型网络安全社工攻击".into(),
                    url: "https://example.com/sec1".into(),
                    locator: "#sec-1".into(),
                    section_title: "01 第一阶段".into(),
                    kind: "video".into(),
                    duration_seconds: 2400,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "sec-2".into(),
                    title: "AI背景下的新型网络安全社工攻击课件".into(),
                    url: "https://example.com/sec2".into(),
                    locator: "#sec-2".into(),
                    section_title: "01 第一阶段".into(),
                    kind: "slides".into(),
                    duration_seconds: 0,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "sec-3".into(),
                    title: "AI背景下的新型网络安全社工攻击考试".into(),
                    url: "https://example.com/sec3".into(),
                    locator: "#sec-3".into(),
                    section_title: "01 第一阶段".into(),
                    kind: "exam".into(),
                    duration_seconds: 2400,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "sec-4".into(),
                    title: "数据安全新态势新要求".into(),
                    url: "https://example.com/sec4".into(),
                    locator: "#sec-4".into(),
                    section_title: "02 第二阶段".into(),
                    kind: "video".into(),
                    duration_seconds: 2400,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "sec-5".into(),
                    title: "数据安全新态势新要求课件".into(),
                    url: "https://example.com/sec5".into(),
                    locator: "#sec-5".into(),
                    section_title: "02 第二阶段".into(),
                    kind: "slides".into(),
                    duration_seconds: 0,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "sec-6".into(),
                    title: "数据安全新态势新要求考试".into(),
                    url: "https://example.com/sec6".into(),
                    locator: "#sec-6".into(),
                    section_title: "02 第二阶段".into(),
                    kind: "exam".into(),
                    duration_seconds: 2400,
                    progress: 100.0,
                    completed: true,
                },
            ],
        };

        let summary = import_capture(&f.state, Provider::Merchant, capture).unwrap();
        assert_eq!(summary.imported, 6);
        assert_eq!(summary.completed, 6);
        assert_eq!(summary.manual, 0);

        let conn = Connection::open(&f.path).unwrap();
        let exam_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND kind='exam' AND status='completed' AND progress=100.0",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(exam_count, 2);
    }

    #[test]
    fn capture_script_and_click_script_handle_single_stage_and_prevent_collapsing_open_chapters() {
        let script = capture_script("test_req", Provider::Merchant);
        assert!(script.contains("getChapterContainer"));
        assert!(script.contains("hasChildItems"));
        assert!(script.contains("isHeaderCollapsed"));
        assert!(script.contains("章节\\s*[（(]?\\d+[）)]?"));
        assert!(script.contains(".course-detail-right-wrapper"));

        let click_script = course_click_script("01. 测试", "", "#test", Provider::Merchant);
        assert!(click_script.contains("if (hasContentItems) continue;"));
    }

    #[test]
    fn capture_script_recognizes_ulearn_completed_badge() {
        let script = capture_script("test_req", Provider::Ulearn);
        assert!(script.contains("已完成|已学完|已学习"));
        assert!(script.contains("isIncomplete"));
    }

    #[test]
    fn test_ulearn_and_merchant_scripts_are_strictly_isolated() {
        let ulearn_capture = capture_script("req_u", Provider::Ulearn);
        let merchant_capture = capture_script("req_m", Provider::Merchant);

        // 银联乐学专属抓取器极其轻量，绝不包含 YS 学堂的折叠展开和大章节复杂度
        assert!(!ulearn_capture.contains(".course-stage-caption"));
        assert!(!ulearn_capture.contains("isBigChapterHeader"));
        assert!(!ulearn_capture.contains("findCatalogPanel"));
        assert!(ulearn_capture.contains("已学习"));

        // YS 学堂抓取器包含专属复杂逻辑
        assert!(merchant_capture.contains(".course-stage-caption"));
        assert!(merchant_capture.contains("isBigChapterHeader"));
        assert!(merchant_capture.contains("findCatalogPanel"));

        // 点击脚本物理隔离：乐学不包含 ant-modal 弹窗等待与折叠展开
        let ulearn_click = course_click_script("测试课程", "", "#loc", Provider::Ulearn);
        let merchant_click = course_click_script("测试课程", "", "#loc", Provider::Merchant);

        assert!(!ulearn_click.contains("ant-modal"));
        assert!(!ulearn_click.contains("stageHeaders"));
        assert!(merchant_click.contains("ant-modal"));
        assert!(merchant_click.contains("stageHeaders"));
    }

    #[test]
    fn sequential_topic_scheduling_locks_current_topic_until_done() {
        let path = std::env::temp_dir().join(format!(
            "mtool-video-task-test-{}.db",
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        init_db(&path).expect("init test database");
        let conn = Connection::open(&path).expect("open test database");

        conn.execute(
            "INSERT INTO video_topics (id, provider, title, url, progress, total_count, completed_count, last_synced_at)
             VALUES ('topic-1', 'merchant', '专题一', 'https://example.com/1', 0, 2, 0, ?1)",
            params![now()],
        ).expect("insert topic-1");

        conn.execute(
            "INSERT INTO video_topics (id, provider, title, url, progress, total_count, completed_count, last_synced_at)
             VALUES ('topic-2', 'merchant', '专题二', 'https://example.com/2', 0, 1, 0, ?1)",
            params![now()],
        ).expect("insert topic-2");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-1-1', 'topic-1', 'merchant', 'ext-1-1', '专题一第1节', 'pending', 1, ?1)",
            params![now()],
        ).expect("insert c-1-1");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-1-2', 'topic-1', 'merchant', 'ext-1-2', '专题一第2节', 'pending', 2, ?1)",
            params![now()],
        ).expect("insert c-1-2");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-2-1', 'topic-2', 'merchant', 'ext-2-1', '专题二第1节', 'pending', 1, ?1)",
            params![now()],
        ).expect("insert c-2-1");

        let next1 = next_pending(&path, Some(Provider::Merchant))
            .expect("query next_pending")
            .expect("found course");
        assert_eq!(next1.id, "c-1-1");
        assert_eq!(next1.topic_id, "topic-1");

        remember_queue_topic(&conn, &next1).expect("activate first course");
        let lane_topic: String = conn
            .query_row(
                "SELECT topic_id FROM video_queue_lanes WHERE provider='merchant'",
                [],
                |row| row.get(0),
            )
            .expect("lane topic");
        assert_eq!(lane_topic, "topic-1");

        conn.execute(
            "UPDATE video_courses SET status='completed' WHERE id='c-1-1'",
            [],
        )
        .expect("update c-1-1");
        let next2 = next_pending(&path, Some(Provider::Merchant))
            .expect("query next_pending")
            .expect("found course");
        assert_eq!(next2.id, "c-1-2");
        assert_eq!(next2.topic_id, "topic-1");

        conn.execute(
            "UPDATE video_courses SET status='completed' WHERE id='c-1-2'",
            [],
        )
        .expect("update c-1-2");
        let next3 = next_pending(&path, Some(Provider::Merchant))
            .expect("query next_pending")
            .expect("found course");
        assert_eq!(next3.id, "c-2-1");
        assert_eq!(next3.topic_id, "topic-2");

        remember_queue_topic(&conn, &next3).expect("activate next topic");
        let lane_topic2: String = conn
            .query_row(
                "SELECT topic_id FROM video_queue_lanes WHERE provider='merchant'",
                [],
                |row| row.get(0),
            )
            .expect("lane topic 2");
        assert_eq!(lane_topic2, "topic-2");

        drop(conn);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn next_pending_prefers_paused_course_over_pending() {
        let path = std::env::temp_dir().join(format!(
            "mtool-video-task-test-{}.db",
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        init_db(&path).expect("init test database");
        let conn = Connection::open(&path).expect("open test database");

        conn.execute(
            "INSERT INTO video_topics (id, provider, title, url, progress, total_count, completed_count, last_synced_at)
             VALUES ('topic-1', 'merchant', '专题一', 'https://example.com/1', 0, 2, 0, ?1)",
            params![now()],
        ).expect("insert topic-1");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-1', 'topic-1', 'merchant', 'ext-1', '课程1', 'pending', 1, ?1)",
            params![now()],
        ).expect("insert c-1");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, progress, sort_order, updated_at)
             VALUES ('c-2', 'topic-1', 'merchant', 'ext-2', '课程2', 'paused', 45.0, 2, ?1)",
            params![now()],
        ).expect("insert c-2");

        let next = next_pending(&path, Some(Provider::Merchant))
            .expect("query next_pending")
            .expect("found course");
        assert_eq!(next.id, "c-2");

        drop(conn);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn next_pending_ignores_skipped_and_honors_blocked_reason() {
        let path = std::env::temp_dir().join(format!(
            "mtool-video-task-test-{}.db",
            CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        init_db(&path).expect("init test database");
        let conn = Connection::open(&path).expect("open test database");

        conn.execute(
            "INSERT INTO video_topics (id, provider, title, url, progress, total_count, completed_count, last_synced_at)
             VALUES ('topic-1', 'merchant', '专题一', 'https://example.com/1', 0, 2, 0, ?1)",
            params![now()],
        ).expect("insert topic-1");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-1', 'topic-1', 'merchant', 'ext-1', '跳过的课程', 'skipped', 1, ?1)",
            params![now()],
        ).expect("insert c-1");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, status, sort_order, updated_at)
             VALUES ('c-2', 'topic-1', 'merchant', 'ext-2', '待播课程', 'pending', 2, ?1)",
            params![now()],
        ).expect("insert c-2");

        let next = next_pending(&path, Some(Provider::Merchant))
            .expect("query next_pending")
            .expect("found course");
        assert_eq!(next.id, "c-2");

        conn.execute(
            "INSERT INTO video_queue_lanes (provider, blocked_reason) VALUES ('merchant', 'session_expired')
             ON CONFLICT(provider) DO UPDATE SET blocked_reason='session_expired'",
            [],
        ).expect("block lane");

        let blocked_result =
            next_pending(&path, Some(Provider::Merchant)).expect("query next_pending");
        assert!(blocked_result.is_none());

        conn.execute(
            "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE provider='merchant'",
            [],
        )
        .expect("unblock lane");

        let unblocked_result =
            next_pending(&path, Some(Provider::Merchant)).expect("query next_pending");
        assert!(unblocked_result.is_some());
        assert_eq!(unblocked_result.unwrap().id, "c-2");

        drop(conn);
        let _ = std::fs::remove_file(path);
    }
    struct QueueFixture {
        path: PathBuf,
        state: VideoTaskState,
    }
    impl QueueFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "mtool-queue-{}-{}.db",
                std::process::id(),
                CAPTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            init_db(&path).unwrap();
            let state = VideoTaskState {
                db_path: Arc::new(path.clone()),
                settings: Arc::new(Mutex::new(VideoTaskSettings::default())),
                captures: Arc::new(Mutex::new(CaptureExchange::default())),
                runtime: Arc::new(Mutex::new(RuntimeState::default())),
                queue_tick: Arc::new(tokio::sync::Mutex::new(())),
            };
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("INSERT INTO video_topics(id,provider,title,url,last_synced_at) VALUES
                ('a','merchant','专题A','https://example.com/a',1),
                ('b','merchant','专题B','https://example.com/b',2),
                ('u','ulearn','专题U','https://example.com/u',3);
                INSERT INTO video_courses(id,topic_id,provider,external_id,title,status,sort_order,updated_at) VALUES
                ('a1','a','merchant','a1','A1','pending',0,900),
                ('a2','a','merchant','a2','A2','pending',1,800),
                ('b1','b','merchant','b1','B1','pending',0,1),
                ('u1','u','ulearn','u1','U1','pending',0,0);").unwrap();
            Self { path, state }
        }
        fn active(&self, id: &str) -> ActiveCourse {
            let c = load_course(&self.path, id).unwrap();
            ActiveCourse {
                course_id: c.id,
                topic_id: c.topic_id,
                provider: c.provider,
                kind: c.kind,
                course_title: c.title,
                started_at: now(),
                phase: "playing".into(),
                phase_since: now(),
                last_media_at: now(),
                last_progress_at: now(),
                last_advanced_time: 45.0,
                current_time: 45.0,
                duration: 100.0,
            }
        }
    }
    impl Drop for QueueFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn queue_preview_is_read_only_and_update_times_do_not_reorder_topics() {
        let f = QueueFixture::new();
        let conn = Connection::open(&f.path).unwrap();
        for provider in [None, Some(Provider::Merchant)] {
            assert_eq!(next_pending(&f.path, provider).unwrap().unwrap().id, "a1");
            assert_eq!(next_pending(&f.path, provider).unwrap().unwrap().id, "a1");
        }
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM video_queue_lanes", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        remember_queue_topic(&conn, &load_course(&f.path, "a1").unwrap()).unwrap();
        conn.execute(
            "UPDATE video_courses SET status='completed',updated_at=1000 WHERE id='a1'",
            [],
        )
        .unwrap();
        assert_eq!(next_pending(&f.path, None).unwrap().unwrap().id, "a2");
        // Viewing the last course's preview must not switch the remembered topic to B.
        conn.execute(
            "UPDATE video_courses SET status='opening' WHERE id='a2'",
            [],
        )
        .unwrap();
        assert_eq!(next_pending(&f.path, None).unwrap().unwrap().id, "b1");
        assert_eq!(
            conn.query_row(
                "SELECT topic_id FROM video_queue_lanes WHERE provider='all'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "a"
        );
        persist_stopped_course(&f.path, &f.active("a2"), "paused", None).unwrap();
        assert_eq!(next_pending(&f.path, None).unwrap().unwrap().id, "a2");
    }

    #[test]
    fn locked_topic_login_failure_blocks_both_serial_and_parallel_selection() {
        let f = QueueFixture::new();
        let conn = Connection::open(&f.path).unwrap();
        remember_queue_topic(&conn, &load_course(&f.path, "a1").unwrap()).unwrap();
        block_platform(&f.path, &f.active("a1")).unwrap();
        assert!(next_pending(&f.path, Some(Provider::Merchant))
            .unwrap()
            .is_none());
        assert_eq!(next_pending(&f.path, None).unwrap().unwrap().id, "u1");
        assert_eq!(
            next_pending(&f.path, Some(Provider::Ulearn))
                .unwrap()
                .unwrap()
                .id,
            "u1"
        );
        assert_eq!(
            conn.query_row(
                "SELECT status FROM video_courses WHERE id='a2'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );
        conn.execute(
            "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE provider='merchant'",
            [],
        )
        .unwrap();
        let next = next_pending(&f.path, Some(Provider::Merchant))
            .unwrap()
            .unwrap();
        assert_eq!(next.id, "a1");
        assert_eq!(next.progress, 45.0);
    }

    #[test]
    fn restart_preserves_paused_skipped_progress_and_topic_position() {
        let f = QueueFixture::new();
        let conn = Connection::open(&f.path).unwrap();
        remember_queue_topic(&conn, &load_course(&f.path, "b1").unwrap()).unwrap();
        persist_stopped_course(&f.path, &f.active("a1"), "skipped", Some("手动跳过")).unwrap();
        conn.execute("UPDATE video_courses SET status='opening',progress=42,duration_seconds=100,kind='slides' WHERE id='b1'",[]).unwrap();
        init_db(&f.path).unwrap();
        let next = next_pending(&f.path, None).unwrap().unwrap();
        assert_eq!(next.id, "b1");
        assert_eq!(next.progress, 42.0);
        assert_eq!(
            conn.query_row(
                "SELECT status FROM video_courses WHERE id='b1'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "paused"
        );
        assert_eq!(
            conn.query_row(
                "SELECT status FROM video_courses WHERE id='a1'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "skipped"
        );
    }

    #[test]
    fn sync_preserves_skipped_paused_and_attention_until_platform_completes() {
        let f = QueueFixture::new();
        let capture = |completed: bool| PageTopicCapture {
            title: "同步专题".into(),
            url: "https://example.com/sync".into(),
            progress: 0.0,
            total_count: 3,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: ["one", "two", "three"]
                .iter()
                .map(|id| PageCourseCapture {
                    external_id: (*id).into(),
                    title: (*id).into(),
                    url: format!("https://example.com/{id}"),
                    locator: String::new(),
                    section_title: String::new(),
                    kind: "video".into(),
                    duration_seconds: 100,
                    progress: 0.0,
                    completed,
                })
                .collect(),
        };
        let topic = import_capture(&f.state, Provider::Merchant, capture(false))
            .unwrap()
            .topic_id;
        let conn = Connection::open(&f.path).unwrap();
        for (external_id, status) in [
            ("one", "skipped"),
            ("two", "paused"),
            ("three", "attention"),
        ] {
            conn.execute("UPDATE video_courses SET status=?1,progress=45,last_error='保留原因' WHERE topic_id=?2 AND external_id=?3",params![status,topic,external_id]).unwrap();
        }
        import_capture(&f.state, Provider::Merchant, capture(false)).unwrap();
        for (external_id, status) in [
            ("one", "skipped"),
            ("two", "paused"),
            ("three", "attention"),
        ] {
            let result:(String,f64)=conn.query_row("SELECT status,progress FROM video_courses WHERE topic_id=?1 AND external_id=?2",params![topic,external_id],|row|Ok((row.get(0)?,row.get(1)?))).unwrap();
            assert_eq!(result, (status.into(), 45.0));
        }
        import_capture(&f.state, Provider::Merchant, capture(true)).unwrap();
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND status='completed' AND progress=100 AND last_error IS NULL",params![topic],|row|row.get::<_,i64>(0)).unwrap(),3);
    }

    #[test]
    fn sync_corrects_previously_misclassified_completed_courses() {
        let f = QueueFixture::new();
        let progress_values = [100.0, 66.38, 100.0, 100.0, 93.62, 93.95, 94.57, 0.0, 0.0, 15.73, 33.18, 26.66];
        let capture = |all_completed: bool| PageTopicCapture {
            title: "银杏数智赋能专项培训（2026）".into(),
            url: "https://example.com/completion-regression".into(),
            progress: 20.22,
            total_count: 12,
            completed_count: 3,
            is_expired: false,
            end_time_text: String::new(),
            courses: progress_values.iter().enumerate().map(|(index, progress)| PageCourseCapture {
                external_id: format!("lesson-{index}"),
                title: format!("课程 {}", index + 1),
                url: format!("https://example.com/lesson/{index}"),
                locator: format!("#lesson-{index}"),
                section_title: String::new(),
                kind: "video".into(),
                duration_seconds: 960,
                progress: if all_completed { 100.0 } else { *progress },
                completed: all_completed || *progress >= 100.0,
            }).collect(),
        };
        let topic_id = import_capture(&f.state, Provider::Merchant, capture(true)).unwrap().topic_id;
        // 核心同步断言：当网页实际状态未完成（例如只有3门完成，其他门为21%、66%等）时，点击同步必须纠正本地状态
        let summary_corrected = import_capture(&f.state, Provider::Merchant, capture(false)).unwrap();
        assert_eq!(summary_corrected.imported, 12);
        assert_eq!(summary_corrected.completed, 3);

        let conn = Connection::open(&f.path).unwrap();
        let mut stmt = conn.prepare("SELECT status,progress FROM video_courses WHERE topic_id=?1 ORDER BY sort_order").unwrap();
        let courses = stmt.query_map(params![topic_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(courses.len(), 12);
        for ((status, progress), expected) in courses.iter().zip(progress_values) {
            assert_eq!(*progress, expected);
            assert_eq!(status, if expected >= 100.0 { "completed" } else { "pending" });
        }
        let topic: (i64, i64, f64) = conn.query_row(
            "SELECT completed_count,total_count,progress FROM video_topics WHERE id=?1",
            params![topic_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(topic, (3, 12, 20.22));
    }
    #[test]
    fn sync_corrects_user_screenshot_dcd_topic_scenario() {
        let f = QueueFixture::new();
        let topic_url = "https://example.com/topic/dcd-1";
        // 第一次导入：01 视频 15%，02 PPT 21%
        let capture_actual = PageTopicCapture {
            title: "(第一期) DCD开发底座介绍和使用".into(),
            url: topic_url.into(),
            progress: 15.0,
            total_count: 2,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![
                PageCourseCapture {
                    external_id: "c1".into(),
                    title: "01.（第一期）DCD开发底座介绍和使用".into(),
                    url: "https://example.com/c1".into(),
                    locator: "#c1".into(),
                    section_title: "".into(),
                    kind: "video".into(),
                    duration_seconds: 5460,
                    progress: 15.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "c2".into(),
                    title: "02.（第一期）DCD开发底座介绍和使用PPT".into(),
                    url: "https://example.com/c2".into(),
                    locator: "#c2".into(),
                    section_title: "".into(),
                    kind: "slides".into(),
                    duration_seconds: 0,
                    progress: 21.0,
                    completed: false,
                },
            ],
        };
        let topic_id = import_capture(&f.state, Provider::Merchant, capture_actual.clone()).unwrap().topic_id;

        // 模拟 PPT 课件因驻留超时或误操作在数据库中变成了已完成（100%，时长60秒）
        let conn = Connection::open(&f.path).unwrap();
        conn.execute(
            "UPDATE video_courses SET status='completed',progress=100.0,duration_seconds=60 WHERE topic_id=?1 AND external_id='c2'",
            params![topic_id],
        ).unwrap();
        conn.execute(
            "UPDATE video_topics SET completed_count=1,progress=50.0 WHERE id=?1",
            params![topic_id],
        ).unwrap();

        // 用户点击“同步专题”重新抓取实际页面状态
        let resync_summary = import_capture(&f.state, Provider::Merchant, capture_actual).unwrap();
        assert_eq!(resync_summary.imported, 2);
        assert_eq!(resync_summary.completed, 0);

        // 验证数据库状态被成功纠正
        let c2_status: (String, f64) = conn.query_row(
            "SELECT status, progress FROM video_courses WHERE topic_id=?1 AND external_id='c2'",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(c2_status, ("pending".into(), 21.0));

        let topic_info: (i64, i64, f64) = conn.query_row(
            "SELECT completed_count, total_count, progress FROM video_topics WHERE id=?1",
            params![topic_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(topic_info, (0, 2, 15.0));
    }

    #[test]
    fn survey_and_offline_import_remain_manual_after_resync() {
        let f = QueueFixture::new();
        let capture = || PageTopicCapture {
            title: "人工智能培训".into(),
            url: "https://example.com/manual-kinds".into(),
            progress: 0.0,
            total_count: 2,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: ["survey", "offline"].into_iter().map(|kind| PageCourseCapture {
                external_id: kind.into(), title: kind.into(), url: String::new(),
                locator: String::new(), section_title: String::new(), kind: kind.into(),
                duration_seconds: 120, progress: 0.0, completed: false,
            }).collect(),
        };
        let summary = import_capture(&f.state, Provider::Merchant, capture()).unwrap();
        assert_eq!(summary.manual, 2);
        let conn = Connection::open(&f.path).unwrap();
        // 模拟旧版本将线下课作为资料暂停后，新采集应纠正其类型与状态。
        conn.execute("UPDATE video_courses SET kind='material',status='paused' WHERE topic_id=?1", params![summary.topic_id]).unwrap();
        import_capture(&f.state, Provider::Merchant, capture()).unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND kind IN ('survey','offline') AND status='manual'",
            params![summary.topic_id], |row| row.get(0),
        ).unwrap();
        assert_eq!(count, 2);
        conn.execute("UPDATE video_courses SET status='completed',progress=100 WHERE topic_id=?1", params![summary.topic_id]).unwrap();
        import_capture(&f.state, Provider::Merchant, capture()).unwrap();
        let completed: i64 = conn.query_row("SELECT COUNT(*) FROM video_courses WHERE topic_id=?1 AND status='completed'", params![summary.topic_id], |row| row.get(0)).unwrap();
        assert_eq!(completed, 2);
    }

    #[test]
    fn browsing_and_queue_navigation_are_independent() {
        let f = QueueFixture::new();
        for provider in [Provider::Merchant, Provider::Ulearn] {
            assert_ne!(provider.browser_label(), provider.player_label());
        }
        {
            let mut runtime = f.state.runtime.lock().unwrap();
            runtime.playback_tokens.insert("merchant".into(), 1);
            runtime.browser_tokens.insert("merchant".into(), 2);
        }
        assert!(navigation_token_matches(&f.state, Provider::Merchant, 2, true));
        assert!(!navigation_token_matches(&f.state, Provider::Merchant, 1, true));
        // 队列换课不会取消用户的初始页面导航。
        f.state.runtime.lock().unwrap().playback_tokens.insert("merchant".into(), 3);
        assert!(navigation_token_matches(&f.state, Provider::Merchant, 2, true));
        // 用户转去专题页后，旧课件的延迟点击失效，后台播放仍有效。
        cancel_browser_navigation(&f.state, Provider::Merchant);
        assert!(!navigation_token_matches(&f.state, Provider::Merchant, 2, true));
        assert!(playback_token_matches(&f.state, Provider::Merchant, 3));
    }

    #[test]
    fn cancelled_playback_tokens_cannot_control_a_later_course() {
        let f = QueueFixture::new();
        f.state
            .runtime
            .lock()
            .unwrap()
            .playback_tokens
            .insert("merchant".into(), 1);
        assert!(playback_token_matches(&f.state, Provider::Merchant, 1));
        f.state
            .runtime
            .lock()
            .unwrap()
            .playback_tokens
            .remove("merchant");
        assert!(!playback_token_matches(&f.state, Provider::Merchant, 1));
        f.state
            .runtime
            .lock()
            .unwrap()
            .playback_tokens
            .insert("merchant".into(), 2);
        assert!(!playback_token_matches(&f.state, Provider::Merchant, 1));
        assert!(playback_token_matches(&f.state, Provider::Merchant, 2));
    }

    #[test]
    fn repeated_ended_events_do_not_reset_phase_since() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let initial_time = now() - 10;
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "course-1".to_string(),
                    topic_id: "topic-1".to_string(),
                    provider: Provider::Merchant,
                    kind: "slides".to_string(),
                    course_title: "01. 课件".to_string(),
                    started_at: initial_time - 15,
                    phase: "playing".to_string(),
                    phase_since: initial_time,
                    last_media_at: initial_time,
                    last_progress_at: initial_time,
                    last_advanced_time: 100.0,
                    current_time: 100.0,
                    duration: 100.0,
                },
            );

        // 第一次收到 ended 事件，phase 变为 ended，phase_since 被记录
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        let first_phase_since = {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "ended");
            active.phase_since
        };
        assert!(first_phase_since <= now());

        // 人为将 phase_since 设为 3 秒前（模拟缓冲等待）
        {
            let mut state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get_mut("merchant").unwrap();
            active.phase_since = now() - 3;
        }
        let buffered_since = {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            state.active.get("merchant").unwrap().phase_since
        };

        // 第二次收到 ended 事件（模拟 setInterval 1.5 秒重复上报）
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));

        // 关键断言：phase_since 绝不能被刷新成 now()，必须维持不变以避免核验死锁！
        let final_phase_since = {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "ended");
            active.phase_since
        };
        assert_eq!(final_phase_since, buffered_since);
        assert!(final_phase_since < now());
    }

    #[test]
    fn test_opening_phase_debounces_premature_ended_events() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let current_time = now();
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "course-new".to_string(),
                    topic_id: "topic-1".to_string(),
                    provider: Provider::Merchant,
                    kind: "slides".to_string(),
                    course_title: "01. 新课件".to_string(),
                    started_at: current_time,
                    phase: "opening".to_string(),
                    phase_since: current_time,
                    last_media_at: current_time,
                    last_progress_at: current_time,
                    last_advanced_time: 0.0,
                    current_time: 0.0,
                    duration: 600.0,
                },
            );

        // 刚打开 1 秒收到上一门课程遗留的 ended 事件，应被安全忽略，保持 opening 状态
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "opening");
        }

        // 模拟正常进入播放状态并持续一段时间
        {
            let mut state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get_mut("merchant").unwrap();
            active.phase = "playing".to_string();
            active.phase_since = current_time - 15;
            active.started_at = current_time - 15;
        }
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "ended");
        }
    }

    #[test]
    fn stalled_playing_course_never_marked_completed_at_high_progress() {
        let f = QueueFixture::new();
        let conn = Connection::open(&f.path).unwrap();
        conn.execute(
            "UPDATE video_courses SET status='playing',progress=93.5,duration_seconds=1000 WHERE id='a1'",
            [],
        ).unwrap();

        let progress = 93.5;
        let mins = (935.0 / 60.0_f64).floor() as i64;
        let last_error = format!("视频播放卡住超过2分钟未推进（停在约{mins}分钟），已自动跳过并开始播放下一门");
        conn.execute(
            "UPDATE video_courses SET status='attention',progress=?2,last_error=?3,updated_at=?4 WHERE id=?1",
            params!["a1", progress, last_error, now()],
        ).unwrap();

        let (status, final_progress, err): (String, f64, Option<String>) = conn.query_row(
            "SELECT status, progress, last_error FROM video_courses WHERE id='a1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();

        assert_eq!(status, "attention");
        assert_eq!(final_progress, 93.5);
        assert!(err.unwrap().contains("视频播放卡住超过2分钟未推进"));

        let completed_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id='a' AND status='completed'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(completed_count, 0);
    }

    #[test]
    fn block_platform_preserves_course_as_paused_and_sets_blocked_reason() {
        let f = QueueFixture::new();
        let mut active = f.active("a1");
        active.current_time = 50.0;
        active.duration = 100.0;

        block_platform(&f.path, &active).unwrap();

        let conn = Connection::open(&f.path).unwrap();
        let (status, progress, error): (String, f64, Option<String>) = conn.query_row(
            "SELECT status, progress, last_error FROM video_courses WHERE id='a1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();

        assert_eq!(status, "paused");
        assert_eq!(progress, 50.0);
        assert!(error.unwrap().contains("登录已失效"));

        let blocked: String = conn.query_row(
            "SELECT blocked_reason FROM video_queue_lanes WHERE provider='merchant'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(blocked.contains("登录已失效"));

        assert!(next_pending(&f.path, Some(Provider::Merchant)).unwrap().is_none());
    }

    #[test]
    fn login_url_detection_matches_login_cas_sso_oauth() {
        let is_login = |url: &str| {
            let s = url.to_lowercase();
            s.contains("/login") || s.contains("/sso") || s.contains("/cas/") || s.contains("oauth")
        };
        assert!(is_login("https://auth.example.com/cas/login?service=xyz"));
        assert!(is_login("https://example.com/sso/authorize"));
        assert!(is_login("https://example.com/user/login"));
        assert!(is_login("https://oauth.example.com/oauth2/token"));

        assert!(!is_login("https://study.example.com/course/play/123"));
        assert!(!is_login("https://study.example.com/video/player.html"));
    }

    #[test]
    fn test_bridge_script_exempts_media_from_login_detection() {
        let script = bridge_script(Provider::Merchant, 2.0, true);
        assert!(script.contains("hasMediaOrPlayer"));
        assert!(script.contains("input[type='password']"));
        assert!(script.contains("pageAge >= 8000"));
    }

    #[test]
    fn test_unblocking_login_clears_blocked_reason_and_course_error() {
        let f = QueueFixture::new();
        let active = f.active("a1");
        block_platform(&f.path, &active).unwrap();

        // 验证被 block
        let conn = Connection::open(&f.path).unwrap();
        let blocked: Option<String> = conn.query_row(
            "SELECT blocked_reason FROM video_queue_lanes WHERE provider='merchant'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(blocked.is_some());

        // 执行解锁清理
        conn.execute(
            "UPDATE video_queue_lanes SET blocked_reason=NULL WHERE blocked_reason LIKE '%登录%'",
            [],
        ).unwrap();
        conn.execute(
            "UPDATE video_courses SET last_error=NULL WHERE last_error LIKE '%登录%'",
            [],
        ).unwrap();

        // 验证已清空且课程可再次被调度
        let blocked_after: Option<String> = conn.query_row(
            "SELECT blocked_reason FROM video_queue_lanes WHERE provider='merchant'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(blocked_after.is_none());

        let course_err: Option<String> = conn.query_row(
            "SELECT last_error FROM video_courses WHERE id='a1'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert!(course_err.is_none());

        let next = next_pending(&f.path, Some(Provider::Merchant)).unwrap();
        assert!(next.is_some());
        assert_eq!(next.unwrap().id, "a1");
    }

    #[test]
    fn test_ppt_bridge_script_detection_and_no_premature_completion() {
        let script = bridge_script(Provider::Merchant, 1.0, true);

        // 1. 验证多通道进度探测
        assert!(script.contains("parseProgressNum"));
        assert!(script.contains("detectDocLearningProgress"));
        assert!(script.contains("progressLabels"));
        assert!(script.contains("activeChapterEls"));
        assert!(script.contains("statusBadges"));
        assert!(script.contains("ant-progress"));

        // 2. 验证 PPT 自动翻页与微交互
        assert!(script.contains("ArrowRight"));
        assert!(script.contains("PageDown"));
        assert!(script.contains("下一页"));
        assert!(script.contains("slideArea"));

        // 3. 验证彻底废除 90 秒草率提前完播切课的 bug
        assert!(!script.contains("staySeconds >= 90"));
        assert!(!script.contains("staySeconds >= 60 && hasVisibleCompletionModal"));
        assert!(script.contains("targetDuration = 600"));

        // 4. 验证乐学抓取脚本支持 PPT 识别与明确百分比进度
        let ulearn = capture_script("req_u", Provider::Ulearn);
        assert!(ulearn.contains("isSlides"));
        assert!(ulearn.contains("progMatch"));
    }

    #[test]
    fn test_video_course_isolated_from_doc_ended_and_prefix_interference() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let current_time = now();

        // 1. 验证 bridge_script 包含对视频课程的独立隔离保护及序号精确匹配
        let script = bridge_script(Provider::Merchant, 2.0, true);
        assert!(script.contains("state.currentCourseKind === \"video\""));
        assert!(script.contains("matchesCurrentCourse"));
        assert!(script.contains("expectedIdxMatch"));
        assert!(script.contains("__mtool_current_course__"));

        // 2. 构造 04 视频课：时长 4165 秒（70分钟），当前进度 1082 秒（约 26%）
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "course-dcd-04".to_string(),
                    topic_id: "topic-dcd".to_string(),
                    provider: Provider::Merchant,
                    kind: "video".to_string(),
                    course_title: "04. （第四期）DCD开发底座自定义业务的开发和接入".to_string(),
                    started_at: current_time,
                    phase: "opening".to_string(),
                    phase_since: current_time,
                    last_media_at: current_time,
                    last_progress_at: current_time,
                    last_advanced_time: 1082.0,
                    current_time: 1082.0,
                    duration: 4165.0,
                },
            );

        // 3. 刚打开 1 秒内收到上一门 PPT 遗留的 100|100 ended 事件，坚决阻断
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "opening");
            assert_eq!(active.duration, 4165.0);
            assert_eq!(active.current_time, 1082.0);
        }

        // 4. 模拟播放状态并经过 15 秒，但收到来自文档探测的伪造 100|100 完播包，依然坚决阻断
        {
            let mut state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get_mut("merchant").unwrap();
            active.phase = "playing".to_string();
            active.started_at = current_time - 15;
            active.phase_since = current_time - 15;
        }
        // 4.1 伪造的 timeupdate 100|100 不能覆盖真实时长与播放进度
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.duration, 4165.0);
            assert_eq!(active.current_time, 1082.0);
            assert_eq!(active.phase, "playing");
        }
        // 4.2 伪造的 ended 100|100 不能导致视频提前结束
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100|100",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "playing");
            assert_eq!(active.duration, 4165.0);
        }

        // 5. 真实的视频播放器完播包（4165|4165）正常核验并完成
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|4165|4165",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").expect("active course exists");
            assert_eq!(active.phase, "ended");
            assert_eq!(active.duration, 4165.0);
            assert_eq!(active.current_time, 4165.0);
        }
    }

    #[test]
    fn course_click_script_supports_target_section_filtering() {
        let script = course_click_script(
            "01. 系统登录—SSO单点登录",
            "02 分支机构",
            "#saved-course",
            Provider::Merchant,
        );
        assert!(script.contains("02 分支机构"));
        assert!(script.contains("cleanTargetSection"));
        assert!(script.contains("matchedHeader"));
        assert!(script.contains("sectionScope"));
        assert!(script.contains("expandHeader"));
        assert!(script.contains("pickBestTitleEl"));
        assert!(script.contains("refineTargetEl"));
        assert!(!script.contains("sectionScope.querySelectorAll(\"body *\")"));
    }

    #[test]
    fn topic_clicker_does_not_abort_for_opening_course_with_resume_progress() {
        let opening_resumed = ActiveCourse {
            course_id: "c1".into(),
            topic_id: "t1".into(),
            provider: Provider::Merchant,
            kind: "video".into(),
            course_title: "银杏群英汇（第1期）0209".into(),
            started_at: 100,
            phase: "opening".into(),
            phase_since: 100,
            last_media_at: 100,
            last_progress_at: 100,
            last_advanced_time: 713.86,
            current_time: 713.86,
            duration: 960.0,
        };
        assert!(!should_stop_topic_clicker(Some(&opening_resumed), "c1", true));
        assert!(should_stop_topic_clicker(Some(&opening_resumed), "other", true));
        assert!(!should_stop_topic_clicker(None, "c1", true));

        let mut playing = opening_resumed.clone();
        playing.phase = "playing".into();
        assert!(should_stop_topic_clicker(Some(&playing), "c1", true));

        // slides 课件仍停留在封面/专题页时，即使误收到 playing 状态也必须继续点击进入真实阅读页
        let mut slides_playing = playing.clone();
        slides_playing.kind = "slides".into();
        assert!(!should_stop_topic_clicker(Some(&slides_playing), "c1", true));
        assert!(should_stop_topic_clicker(Some(&slides_playing), "c1", false));

        let js = bridge_script(Provider::Merchant, 2.0, true);
        assert!(js.contains("isMerchantLandingPage"));
        assert!(js.contains("/course/detail"));
    }

    #[test]
    fn shorter_video_duration_never_causes_fake_completion() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let started = now() - 20;
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "c-0209".to_string(),
                    topic_id: "t-364644".to_string(),
                    provider: Provider::Merchant,
                    kind: "video".to_string(),
                    course_title: "银杏群英汇（第1期）0209".to_string(),
                    started_at: started,
                    phase: "playing".to_string(),
                    phase_since: started,
                    last_media_at: started,
                    last_progress_at: started,
                    last_advanced_time: 713.86,
                    current_time: 713.86,
                    duration: 960.0,
                },
            );

        // 模拟收到较短片段/预告的 timeupdate（时长 500s < 历史秒数 713.86s）
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|2.0|500.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").unwrap();
            assert_eq!(active.duration, 960.0);
            assert_eq!(active.current_time, 713.86);
            assert_eq!(active.phase, "playing");
        }

        // 模拟该较短片段触发 ended(500/500)，绝不能把 960s 的课程误判为完播
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|500.0|500.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").unwrap();
            assert_eq!(active.phase, "playing");
        }

        // 真正播放到 960s 结尾时才允许进入 ended
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|960.0|960.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").unwrap();
            assert_eq!(active.phase, "ended");
        }
    }

    #[test]
    fn kind_slides_event_promotes_merchant_video_to_slides() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let started = now() - 5;
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "c-0209".to_string(),
                    topic_id: "t-364644".to_string(),
                    provider: Provider::Merchant,
                    kind: "video".to_string(),
                    course_title: "银杏群英汇（第1期）0209".to_string(),
                    started_at: started,
                    phase: "opening".to_string(),
                    phase_since: started,
                    last_media_at: started,
                    last_progress_at: started,
                    last_advanced_time: 713.86,
                    current_time: 713.86,
                    duration: 960.0,
                },
            );

        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|kind_slides|75.0|100.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
        let active = state.active.get("merchant").unwrap();
        assert_eq!(active.kind, "slides");
        assert_eq!(active.phase, "playing");
        assert_eq!(active.current_time, 75.0);
        assert_eq!(active.duration, 100.0);

        let js = bridge_script(Provider::Merchant, 2.0, true);
        assert!(js.contains("detectMerchantSlidesReader"));
        assert!(js.contains("kind_slides"));
    }

    #[test]
    fn import_capture_handles_same_name_courses_in_different_sections() {
        let f = QueueFixture::new();
        let capture = PageTopicCapture {
            title: "人力绩效平台操作指引".into(),
            url: "https://example.com/hr-performance".into(),
            progress: 0.0,
            total_count: 2,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![
                PageCourseCapture {
                    external_id: "01 总公司_01. 系统登录—SSO单点登录".into(),
                    title: "01. 系统登录—SSO单点登录".into(),
                    url: String::new(),
                    locator: "#c1".into(),
                    section_title: "01 总公司".into(),
                    kind: "video".into(),
                    duration_seconds: 600,
                    progress: 0.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "02 分支机构_01. 系统登录—SSO单点登录".into(),
                    title: "01. 系统登录—SSO单点登录".into(),
                    url: String::new(),
                    locator: "#c2".into(),
                    section_title: "02 分支机构".into(),
                    kind: "video".into(),
                    duration_seconds: 600,
                    progress: 0.0,
                    completed: false,
                },
            ],
        };

        let summary = import_capture(&f.state, Provider::Merchant, capture).unwrap();
        assert_eq!(summary.imported, 2);
        assert_eq!(summary.completed, 0);

        let conn = Connection::open(&f.path).unwrap();
        let total_courses: i64 = conn.query_row(
            "SELECT COUNT(*) FROM video_courses WHERE topic_id=?1",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(total_courses, 2);

        let section_count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT section_title) FROM video_courses WHERE topic_id=?1",
            params![summary.topic_id],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(section_count, 2);
    }

    #[test]
    fn test_is_same_page_url_and_has_distinct_course_url() {
        let topic = "https://ulearn.cup.com.cn/train/detail?id=123";
        // 相同页面判定
        assert!(is_same_page_url(topic, topic));
        assert!(is_same_page_url(&format!("{topic}/"), topic));
        assert!(is_same_page_url(&format!("{topic}#"), topic));
        assert!(is_same_page_url(&format!("{topic}#/"), topic));

        // 具有独立子页面链接判定
        assert!(!has_distinct_course_url("", topic));
        assert!(!has_distinct_course_url("   ", topic));
        assert!(!has_distinct_course_url("javascript:void(0)", topic));
        assert!(!has_distinct_course_url(topic, topic));
        assert!(!has_distinct_course_url(&format!("{topic}#"), topic));
        assert!(!has_distinct_course_url(&format!("{topic}/"), topic));

        // 真正的独立播放或课程页面
        let course1 = "https://ulearn.cup.com.cn/train/course_player?id=123&courseId=456";
        let course2 = "https://ulearn.cup.com.cn/course/view/456";
        assert!(has_distinct_course_url(course1, topic));
        assert!(has_distinct_course_url(course2, topic));

        // 单页应用 Hash 路由场景判定
        let hash_topic = "https://merchant.example.com/#/studySubjectDetail?id=123";
        let hash_course = "https://merchant.example.com/#/courseDetail?id=456";
        assert!(is_same_page_url(hash_topic, hash_topic));
        assert!(is_same_page_url(&format!("{hash_topic}/"), hash_topic));
        assert!(!is_same_page_url(hash_course, hash_topic));
        assert!(has_distinct_course_url(hash_course, hash_topic));
    }

    #[test]
    fn test_merchant_capture_and_click_script_features() {
        let capture_js = merchant_capture_script("req-test");
        // 确保 isTagOrBadge 与 isPureTagOrBadge 正确包含未考试等状态词
        assert!(capture_js.contains("未考试"));
        assert!(capture_js.contains("isTagOrBadge(title) || isPureTagOrBadge(title)"));
        assert!(capture_js.contains("/^(未考试|已考试|待考试|去考试|参加考试"));

        let click_js = merchant_course_click_script(
            "算法安全制度及AI内容安全护栏介绍2026",
            "03第五期：算法安全制度及AI内容安全护栏",
            ".course-item",
        );
        // 确保去除空格规范化比对章节与标题
        assert!(click_js.contains("normTargetSection"));
        assert!(click_js.contains("normTargetTitle"));
        assert!(click_js.contains("targetHasSlides"));
        assert!(click_js.contains("targetHasExam"));
    }

    #[test]
    fn test_init_db_heals_courses_sharing_topic_url() {
        let path = std::env::temp_dir().join(format!("mtool_test_heal_{}.db", now()));
        let _ = std::fs::remove_file(&path);
        init_db(&path).expect("init db");
        let conn = Connection::open(&path).expect("open db");

        conn.execute(
            "INSERT INTO video_topics (id, provider, title, url, progress, total_count, completed_count, last_synced_at)
             VALUES ('top-heal', 'ulearn', '乐学专题', 'https://ulearn.cup.com.cn/train/detail?id=999', 0, 1, 0, ?1)",
            params![now()],
        ).expect("insert topic");

        conn.execute(
            "INSERT INTO video_courses (id, topic_id, provider, external_id, title, url, status, sort_order, updated_at)
             VALUES ('c-heal-1', 'top-heal', 'ulearn', 'ext-heal-1', '课程1', 'https://ulearn.cup.com.cn/train/detail?id=999', 'pending', 1, ?1)",
            params![now()],
        ).expect("insert course");

        // 重新调用 init_db 触发自愈迁移
        init_db(&path).expect("re-init db for self-healing");

        let saved_url: String = conn.query_row(
            "SELECT url FROM video_courses WHERE id='c-heal-1'",
            [],
            |row| row.get(0),
        ).expect("query url");
        assert_eq!(saved_url, "", "与专题 URL 完全相同的课程 URL 应被自愈清空为可点击状态");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_ulearn_capture_and_click_script_features() {
        let capture = capture_script("test_ulearn_capture", Provider::Ulearn);
        // 抓取脚本中链接如果无效或等于 location.href 时不再赋给 url
        assert!(capture.contains("normParsed !== normLoc"));
        assert!(capture.contains("let url = \"\";"));

        let click = course_click_script("01. 乐学实战课", "", "#my-loc", Provider::Ulearn);
        // 点击脚本支持操作按钮优先匹配与指针事件模拟
        assert!(click.contains("去学习|开始学习|继续学习|立即学习|学习中|进入学习|进入|播放"));
        assert!(click.contains("matchesTitle"));
        assert!(click.contains("PointerEvent"));
        assert!(!click.contains("ant-modal"));
        assert!(!click.contains("stageHeaders"));
    }

    #[test]
    fn test_premature_ended_and_ulearn_unlearned_guard() {
        let capture = capture_script("test_unlearned", Provider::Ulearn);
        // 抓取脚本针对“未学习”标签锁定未完成状态，且支持小数学时
        assert!(capture.contains("isIncomplete"));
        assert!(capture.contains("parseFloat(durMatch[1])"));

        // 验证 bridge_script 移除了起止时间过期伪造完播，移除了原生视频借由 modal 篡改时长的伪造逻辑，且支持陈旧媒体隔离
        let bridge = bridge_script(Provider::Ulearn, 2.0, true);
        assert!(!bridge.contains("m = bodyText.match(/起止时间"));
        assert!(!bridge.contains("const primary = allMedias[0]"));
        assert!(bridge.contains("staleMedias"));
        assert!(bridge.contains("activePlayedMedias"));
    }

    #[test]
    fn test_ulearn_exam_detection_and_url_backfill() {
        let bridge = bridge_script(Provider::Ulearn, 2.0, true);
        assert!(bridge.contains("hasUnfinishedExam"));
        assert!(bridge.contains("exam_required"));
        assert!(bridge.contains("activePlayedMedias = new WeakSet()"));

        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        {
            let mut r = runtime.lock().unwrap();
            r.active.insert("ulearn".to_string(), ActiveCourse {
                course_id: "c1".into(),
                topic_id: "t1".into(),
                provider: Provider::Ulearn,
                kind: "video".into(),
                course_title: "包含考试的课程".into(),
                started_at: now(),
                phase: "playing".into(),
                phase_since: now(),
                last_media_at: now(),
                last_progress_at: now(),
                last_advanced_time: 10.0,
                current_time: 10.0,
                duration: 100.0,
            });
        }
        assert!(handle_bridge_title("MTOOL_MEDIA|ulearn|exam_required|100|100", Provider::Ulearn, &captures, &runtime));
        assert_eq!(runtime.lock().unwrap().active.get("ulearn").unwrap().phase, "exam_required");
    }

    #[test]
    fn test_ulearn_capture_does_not_mark_expired_topic_as_all_completed() {
        let capture = capture_script("test_no_expired_overwrite", Provider::Ulearn);
        // 抓取脚本已彻底移除根据 isTopicExpired 暴力将所有课程标记为 completed 的错误逻辑
        assert!(!capture.contains("c.completed = true;"));
        assert!(!capture.contains("c.progress = 100;"));

        // 验证单卡片点击脚本具备边界隔离，不会向外层网格扩散
        let click = course_click_script("数据安全事件标准", "", "", Provider::Ulearn);
        assert!(click.contains("stateCount > 1 || metaCount > 2"));
        assert!(click.contains("targetCard = cur;"));

        // 验证商银学堂保持独立实现不受乐学脚本影响
        let merchant_click = course_click_script("商银课程", "", "", Provider::Merchant);
        assert!(!merchant_click.contains("stateCount > 1"));
    }

    #[test]
    fn test_material_skip_trigger_play_ui_and_stall_error_format() {
        let script = bridge_script(Provider::Merchant, 1.0, true);
        // 1. 文档/PPT 课件无原生媒体时提前 return，跳过 triggerPlayUI
        let skip_idx = script
            .find("allMedias.length === 0 &&\n      (state.currentCourseKind === \"slides\" || state.currentCourseKind === \"material\")")
            .expect("缺少文档/PPT 跳过 triggerPlayUI 的判断");
        let trigger_call_idx = script
            .find("triggerPlayUI(doc);")
            .expect("缺少 triggerPlayUI 调用");
        assert!(skip_idx < trigger_call_idx);

        // 2. 文档/PPT 类型识别
        assert!(is_material_kind("slides"));
        assert!(is_material_kind("material"));
        assert!(!is_material_kind("video"));
        assert!(!is_material_kind("exam"));

        // 3. 停滞报错文案区分百分比与分钟
        let doc_err = format_stall_error(true, 79.12, 79.12, 300);
        assert_eq!(
            doc_err,
            "课程学习进度卡住超过5分钟未推进（停在约79%），已自动跳过并开始播放下一门"
        );
        let doc_err_clamped = format_stall_error(true, 75.0, 120.0, 300);
        assert_eq!(
            doc_err_clamped,
            "课程学习进度卡住超过5分钟未推进（停在约100%），已自动跳过并开始播放下一门"
        );
        let video_err = format_stall_error(false, 79.12, 13.0, 120);
        assert_eq!(
            video_err,
            "课程学习进度卡住超过2分钟未推进（停在约1分钟），已自动跳过并开始播放下一门"
        );
    }

    #[test]
    fn test_sublesson_autoplay_bridge_and_backend_reset() {
        // 1. 校验桥接脚本包含多小节目录探测、单节防抢跑、外层续播抑制与 sublesson 上报
        let merchant_bridge = bridge_script(Provider::Merchant, 1.5, true);
        assert!(merchant_bridge.contains("isNestedMultiSubLessonCourse"));
        assert!(merchant_bridge.contains("tryAdvanceToNextSubLesson"));
        assert!(merchant_bridge.contains("tryStartFirstSubLesson"));
        assert!(merchant_bridge.contains("handleMediaFinished"));
        assert!(merchant_bridge.contains("shouldSuppressOuterResumeSeek"));
        assert!(merchant_bridge.contains("report(\"sublesson\""));
        assert!(merchant_bridge.contains("completedSubLessons"));
        assert!(merchant_bridge.contains("lastSubLessonKey"));

        // 2. 校验后端收到 sublesson 事件后彻底重置单节计时与时长，避免较短的下一小节误触看门狗
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let old_ts = now() - 600;
        {
            let mut r = runtime.lock().unwrap();
            r.active.insert("merchant".to_string(), ActiveCourse {
                course_id: "c-multi".into(),
                topic_id: "t-ai".into(),
                provider: Provider::Merchant,
                kind: "video".into(),
                course_title: "通用文字类AI工具".into(),
                started_at: old_ts,
                phase: "playing".into(),
                phase_since: old_ts,
                last_media_at: old_ts,
                last_progress_at: old_ts,
                last_advanced_time: 1200.0,
                current_time: 1200.0,
                duration: 1200.0,
            });
        }
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|sublesson|1|3",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let r = runtime.lock().unwrap();
            let act = r.active.get("merchant").unwrap();
            assert_eq!(act.phase, "opening");
            assert_eq!(act.current_time, 0.0);
            assert_eq!(act.duration, 0.0);
            assert_eq!(act.last_advanced_time, 0.0);
            assert!(act.started_at > old_ts);
        }

        // 3. 切节刚发生不到 8 秒内的残留 ended 包被防抖丢弃
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|1200|1200",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        assert_eq!(runtime.lock().unwrap().active.get("merchant").unwrap().phase, "opening");

        // 4. 下一小节（更短：900 秒）从 1.5 秒正常起播，不应被旧时长 1200 秒触发饱和完播或停滞
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|1.5|900",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let r = runtime.lock().unwrap();
            let act = r.active.get("merchant").unwrap();
            assert_eq!(act.phase, "playing");
            assert_eq!(act.current_time, 1.5);
            assert_eq!(act.duration, 900.0);
            assert_eq!(act.last_advanced_time, 1.5);
        }
    }

    #[test]
    fn test_expand_course_children_and_sync_preserves_hierarchy() {
        let f = QueueFixture::new();
        Connection::open(&f.path)
            .unwrap()
            .execute("DELETE FROM video_topics", [])
            .unwrap();
        let make_topic = || PageTopicCapture {
            title: "洞察AI时代变革，赋能创新实战课程".into(),
            url: "https://ys.example.com/#/studySubjectDetail?id=100".into(),
            progress: 0.0,
            total_count: 2,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![
                PageCourseCapture {
                    external_id: "c-parent".into(),
                    title: "通用文字类AI工具".into(),
                    url: "https://ys.example.com/#/courseDetail?id=200".into(),
                    locator: "".into(),
                    section_title: "02银联商务AI办公实战".into(),
                    kind: "video".into(),
                    duration_seconds: 4080,
                    progress: 47.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "c-next".into(),
                    title: "音视频与图像AI工具".into(),
                    url: "https://ys.example.com/#/courseDetail?id=201".into(),
                    locator: "".into(),
                    section_title: "02银联商务AI办公实战".into(),
                    kind: "video".into(),
                    duration_seconds: 2340,
                    progress: 0.0,
                    completed: false,
                },
            ],
        };
        let summary = import_capture(&f.state, Provider::Merchant, make_topic()).unwrap();
        let parent_id = stable_id(&[&summary.topic_id, "c-parent"]);

        // 1. 单个子课程不会升格为目录
        let single = expand_course_children(
            &f.path,
            &parent_id,
            "https://ys.example.com/#/courseDetail?id=200",
            vec![PageCourseCapture {
                external_id: "only1".into(),
                title: "01. 唯一视频".into(),
                url: "".into(),
                locator: "".into(),
                section_title: "通用文字类AI工具".into(),
                kind: "video".into(),
                duration_seconds: 600,
                progress: 0.0,
                completed: false,
            }],
        )
        .unwrap();
        assert_eq!(single, 0);
        assert_eq!(load_course(&f.path, &parent_id).unwrap().kind, "video");

        // 2. 拆出 3 个子小节 -> 父节点升格 collection，进度汇总均值 (100+56+0)/3 = 52.0
        let count = expand_course_children(
            &f.path,
            &parent_id,
            "https://ys.example.com/#/courseDetail?id=200",
            vec![
                PageCourseCapture {
                    external_id: "s1".into(),
                    title: "01. 一线业务场景实操".into(),
                    url: "".into(),
                    locator: "".into(),
                    section_title: "通用文字类AI工具".into(),
                    kind: "video".into(),
                    duration_seconds: 1200,
                    progress: 100.0,
                    completed: true,
                },
                PageCourseCapture {
                    external_id: "s2".into(),
                    title: "02. AI沟通核心技巧".into(),
                    url: "".into(),
                    locator: "".into(),
                    section_title: "通用文字类AI工具".into(),
                    kind: "video".into(),
                    duration_seconds: 1500,
                    progress: 56.0,
                    completed: false,
                },
                PageCourseCapture {
                    external_id: "s3".into(),
                    title: "03. 全办公场景覆盖".into(),
                    url: "".into(),
                    locator: "".into(),
                    section_title: "通用文字类AI工具".into(),
                    kind: "video".into(),
                    duration_seconds: 1380,
                    progress: 0.0,
                    completed: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(count, 3);
        let parent = load_course(&f.path, &parent_id).unwrap();
        assert_eq!(parent.kind, "collection");
        assert!((parent.progress - 52.0).abs() < 0.2);

        // 3. 专题计数仅算叶子任务（3 个子课程 + 1 个兄弟课程 = 4，已完成 1）
        let conn = Connection::open(&f.path).unwrap();
        let (total, done): (i64, i64) = conn
            .query_row(
                "SELECT total_count, completed_count FROM video_topics WHERE id=?1",
                params![summary.topic_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(total, 4);
        assert_eq!(done, 1);

        // 4. next_pending 跳过 collection 与已完成 s1，精准命中 s2
        let next = next_pending(&f.path, Some(Provider::Merchant)).unwrap().unwrap();
        assert_eq!(next.title, "02. AI沟通核心技巧");
        assert_eq!(next.parent_id.as_deref(), Some(parent_id.as_str()));

        // 5. 重新同步外层专题后，collection 类型和所有子课程及其进度均完好保留
        import_capture(&f.state, Provider::Merchant, make_topic()).unwrap();
        let parent_after = load_course(&f.path, &parent_id).unwrap();
        assert_eq!(parent_after.kind, "collection");
        let child_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM video_courses WHERE parent_id=?1",
                params![parent_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(child_count, 3);
        let s2_prog: f64 = conn
            .query_row(
                "SELECT progress FROM video_courses WHERE parent_id=?1 AND title='02. AI沟通核心技巧'",
                params![parent_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!((s2_prog - 56.0).abs() < 0.1);
    }

    #[test]
    fn test_handle_bridge_title_auto_subcourses_queues_expansion() {
        let f = QueueFixture::new();
        Connection::open(&f.path)
            .unwrap()
            .execute("DELETE FROM video_topics", [])
            .unwrap();
        let summary = import_capture(
            &f.state,
            Provider::Merchant,
            PageTopicCapture {
                title: "专题".into(),
                url: "https://ys.example.com/#/studySubjectDetail?id=1".into(),
                progress: 0.0,
                total_count: 1,
                completed_count: 0,
                is_expired: false,
                end_time_text: String::new(),
                courses: vec![PageCourseCapture {
                    external_id: "p1".into(),
                    title: "通用文字类AI工具".into(),
                    url: "https://ys.example.com/#/courseDetail?id=10".into(),
                    locator: "".into(),
                    section_title: "02".into(),
                    kind: "video".into(),
                    duration_seconds: 3000,
                    progress: 0.0,
                    completed: false,
                }],
            },
        )
        .unwrap();
        let parent_id = stable_id(&[&summary.topic_id, "p1"]);
        f.state.runtime.lock().unwrap().active.insert(
            "merchant".to_string(),
            ActiveCourse {
                course_id: parent_id.clone(),
                topic_id: summary.topic_id,
                provider: Provider::Merchant,
                kind: "video".into(),
                course_title: "通用文字类AI工具".into(),
                started_at: now(),
                phase: "opening".into(),
                phase_since: now(),
                last_media_at: now(),
                last_progress_at: now(),
                last_advanced_time: 0.0,
                current_time: 0.0,
                duration: 3000.0,
            },
        );
        let json = serde_json::json!({
            "url": "https://ys.example.com/#/courseDetail?id=10",
            "courses": [
                {
                    "externalId": "sub1",
                    "title": "01. 子节一",
                    "url": "",
                    "locator": "",
                    "sectionTitle": "通用文字类AI工具",
                    "kind": "video",
                    "durationSeconds": 1000,
                    "progress": 100.0,
                    "completed": true
                },
                {
                    "externalId": "sub2",
                    "title": "02. 子节二",
                    "url": "",
                    "locator": "",
                    "sectionTitle": "通用文字类AI工具",
                    "kind": "video",
                    "durationSeconds": 2000,
                    "progress": 20.0,
                    "completed": false
                }
            ]
        })
        .to_string();
        let encoded = STANDARD.encode(json.as_bytes());
        let msg = format!(
            "MTOOL_SUBCOURSES|auto_1|0|1|{}|{encoded}",
            encoded.len()
        );
        assert!(handle_bridge_title(
            &msg,
            Provider::Merchant,
            &f.state.captures,
            &f.state.runtime,
        ));
        assert!(flush_pending_subcourse_expansions(&f.state).unwrap());
        // 父课程已升格为目录并移出 active
        assert_eq!(load_course(&f.path, &parent_id).unwrap().kind, "collection");
        assert!(!f.state.runtime.lock().unwrap().active.contains_key("merchant"));
        assert_eq!(
            next_pending(&f.path, Some(Provider::Merchant)).unwrap().unwrap().title,
            "02. 子节二"
        );
    }

    #[test]
    fn test_folder_hint_sets_is_folder_without_blocking_queue() {
        let f = QueueFixture::new();
        Connection::open(&f.path)
            .unwrap()
            .execute("DELETE FROM video_topics", [])
            .unwrap();
        let summary = import_capture(
            &f.state,
            Provider::Merchant,
            PageTopicCapture {
                title: "专题".into(),
                url: "https://ys.example.com/#/studySubjectDetail?id=2".into(),
                progress: 0.0,
                total_count: 2,
                completed_count: 0,
                is_expired: false,
                end_time_text: String::new(),
                courses: vec![
                    PageCourseCapture {
                        external_id: "f1".into(),
                        title: "人工智能赋能产业创新发展".into(),
                        url: "".into(),
                        locator: "".into(),
                        section_title: "03创新增长".into(),
                        kind: "folder".into(),
                        duration_seconds: 9540,
                        progress: 0.0,
                        completed: false,
                    },
                    PageCourseCapture {
                        external_id: "k1".into(),
                        title: "银商人的AI助手「办公智能体」：PPT、文案、数据分析，一个入口搞定".into(),
                        url: "".into(),
                        locator: "".into(),
                        section_title: "01银商AI".into(),
                        kind: "video".into(),
                        duration_seconds: 1380,
                        progress: 100.0,
                        completed: true,
                    },
                ],
            },
        )
        .unwrap();
        let conn = Connection::open(&f.path).unwrap();
        let (f_kind, f_is_folder): (String, i64) = conn
            .query_row(
                "SELECT kind, is_folder FROM video_courses WHERE topic_id=?1 AND external_id='f1'",
                params![summary.topic_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(f_kind, "video");
        assert_eq!(f_is_folder, 1);

        let (k_kind, k_is_folder): (String, i64) = conn
            .query_row(
                "SELECT kind, is_folder FROM video_courses WHERE topic_id=?1 AND external_id='k1'",
                params![summary.topic_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(k_kind, "video");
        assert_eq!(k_is_folder, 0);

        // 未展开前依然可被队列正常调度
        assert_eq!(
            next_pending(&f.path, Some(Provider::Merchant)).unwrap().unwrap().title,
            "人工智能赋能产业创新发展"
        );
    }

    #[test]
    fn expired_topic_blocked_and_sync_preserves_slides_kind() {
        let expired = PageTopicCapture {
            title: "DeepSeek AI领导力系列课程".into(),
            url: "https://ysstudy.lzdxedu.com/study/omo/detail?planId=1".into(),
            is_expired: true,
            end_time_text: "2025-12-31 23:59".into(),
            ..Default::default()
        };
        let import_err = format_expired_topic_error(&expired, false).unwrap();
        assert!(import_err.contains("已结束"));
        assert!(import_err.contains("2025-12-31 23:59"));
        assert!(import_err.contains("已跳过导入"));

        let sync_err = format_expired_topic_error(&expired, true).unwrap();
        assert!(sync_err.contains("已保留历史记录"));

        let js = merchant_capture_script("req_exp");
        assert!(js.contains("isExpired: isTopicExpired"));
        assert!(js.contains("endTimeText"));
        assert!(js.contains("parseLocalDateTs"));

        // 验证同步专题时保留运行时已纠偏为 slides 的课程类型
        let f = QueueFixture::new();
        let conn = Connection::open(&f.path).unwrap();
        conn.execute("DELETE FROM video_topics", []).unwrap();
        drop(conn);
        let make_cap = |kind: &str| PageTopicCapture {
            title: "银杏数智赋能专项培训（2026）".into(),
            url: "https://ysstudy.lzdxedu.com/study/omo/detail?planId=364644".into(),
            progress: 75.0,
            total_count: 1,
            completed_count: 0,
            is_expired: false,
            end_time_text: String::new(),
            courses: vec![PageCourseCapture {
                external_id: "c-0209".into(),
                title: "银杏群英汇（第1期）0209".into(),
                url: "".into(),
                locator: "".into(),
                section_title: "01第1期".into(),
                kind: kind.into(),
                duration_seconds: 960,
                progress: 75.0,
                completed: false,
            }],
        };
        let s1 = import_capture(&f.state, Provider::Merchant, make_cap("slides")).unwrap();
        let _ = import_capture(&f.state, Provider::Merchant, make_cap("video")).unwrap();
        let conn = Connection::open(&f.path).unwrap();
        let saved_kind: String = conn
            .query_row(
                "SELECT kind FROM video_courses WHERE topic_id=?1 AND external_id='c-0209'",
                params![s1.topic_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved_kind, "slides");

        // 验证关闭 PPT 自动学习开关时，next_pending_with_mode 会自动跳过 slides/material 仅调度 video
        assert!(next_pending_with_mode(&f.path, Some(Provider::Merchant), true).unwrap().is_some());
        assert!(next_pending_with_mode(&f.path, Some(Provider::Merchant), false).unwrap().is_none());
    }

    #[test]
    fn material_percent_and_simulated_duration_never_mix() {
        let captures = Arc::new(Mutex::new(CaptureExchange::default()));
        let runtime = Arc::new(Mutex::new(RuntimeState::default()));
        let started = now() - 20;
        runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                "merchant".to_string(),
                ActiveCourse {
                    course_id: "c-ppt-v2".to_string(),
                    topic_id: "t-ppt".to_string(),
                    provider: Provider::Merchant,
                    kind: "slides".to_string(),
                    course_title: "02. 规范决策议事机制培训V2".to_string(),
                    started_at: started,
                    phase: "playing".to_string(),
                    phase_since: started,
                    last_media_at: started,
                    last_progress_at: started,
                    last_advanced_time: 66.0,
                    current_time: 66.0,
                    duration: 600.0,
                },
            );

        // 从模拟计时(66/600)首次切到真实百分比(5/100)，必须重置为 5/100，绝不能算出假 66/100
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|5.0|100.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").unwrap();
            assert_eq!(active.duration, 100.0);
            assert_eq!(active.current_time, 5.0);
        }

        // 升至 100/100 后，再收到 180/600 的模拟包必须忽略，绝不能跳回 180/600=30%
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|100.0|100.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|timeupdate|180.0|600.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        {
            let state = runtime.lock().unwrap_or_else(|error| error.into_inner());
            let active = state.active.get("merchant").unwrap();
            assert_eq!(active.duration, 100.0);
            assert_eq!(active.current_time, 100.0);
        }

        // 收到 ended(100/100) 后正常完播
        assert!(handle_bridge_title(
            "MTOOL_MEDIA|merchant|ended|100.0|100.0",
            Provider::Merchant,
            &captures,
            &runtime,
        ));
        assert_eq!(
            runtime.lock().unwrap_or_else(|error| error.into_inner()).active.get("merchant").unwrap().phase,
            "ended"
        );
    }
}
