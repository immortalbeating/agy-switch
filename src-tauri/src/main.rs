#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// AGY·SWITCH — Antigravity 账号切换 + 额度监控（Tauri 2 桌面版）
// 架构：进程内嵌 tiny_http 回环服务承载 REST API，首选端口不可用时由系统分配。
// Tauri 原生窗口加载该地址；前端与网页版完全一致。

use base64::Engine;
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
use tauri::{Emitter, Manager};
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW};

mod local_network;
use local_network::{bind_loopback, InstanceGuard, InstanceInfo};
mod cloud_code_error;
mod official_quota;
use official_quota::Usage;

static INSTANCE_INFO: OnceLock<InstanceInfo> = OnceLock::new();
static STARTUP_CHECK_DIR: OnceLock<PathBuf> = OnceLock::new();
static CLI_LOGIN_LOCK: Mutex<()> = Mutex::new(());
static BATCH_LOCK: Mutex<()> = Mutex::new(());
static SWITCH_TARGET: Mutex<Option<String>> = Mutex::new(None);

struct SwitchIntent;

impl SwitchIntent {
    fn begin(id: &str) -> Result<Self, String> {
        let mut target = SWITCH_TARGET.lock().unwrap_or_else(|e| e.into_inner());
        if target.is_some() { return Err("正在切换账号，请稍后重试".into()); }
        *target = Some(id.to_owned());
        Ok(Self)
    }
}

impl Drop for SwitchIntent {
    fn drop(&mut self) {
        *SWITCH_TARGET.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

// Synchronize only work sharing the same CLI login directory. Never wait on
// this mutex while holding the account store lock.
#[derive(Default)]
struct ProfileActivity {
    verified: Option<VerifiedLogin>,
}

struct VerifiedLogin {
    account: String,
    time: Instant,
    revision: official_quota::LoginRevision,
}

impl VerifiedLogin {
    fn matches(&self, id: &str, profile: uuid::Uuid) -> bool {
        self.account == id && self.time.elapsed() < Duration::from_secs(300)
            && official_quota::login_revision(&quota_profile_path(profile)).as_ref() == Some(&self.revision)
    }
}

type ProfileLocks = HashMap<uuid::Uuid, Arc<Mutex<ProfileActivity>>>;

fn profile_locks() -> MutexGuard<'static, ProfileLocks> {
    static PROFILES: OnceLock<Mutex<ProfileLocks>> = OnceLock::new();
    PROFILES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn profile_activity(profile: uuid::Uuid) -> Arc<Mutex<ProfileActivity>> {
    profile_locks().entry(profile).or_default().clone()
}

fn record_login_check(activity: &mut ProfileActivity, profile: uuid::Uuid, view: &Value) {
    activity.verified = None;
    if view["quota"]["error"].as_str() != Some("") { return; }
    if let Some(revision) = official_quota::login_revision(&quota_profile_path(profile)) {
        activity.verified = Some(VerifiedLogin {
            account: view["id"].as_str().unwrap_or_default().to_owned(),
            time: Instant::now(),
            revision,
        });
    }
}

// ============================ 常量 ========================================

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const UA: &str = concat!("AGY-Switch/", env!("CARGO_PKG_VERSION"));
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

// OAuth 客户端仅从私有文件或环境变量加载，保持 antigravity 优先。
const OAUTH_CONFIG_ERROR: &str = "未配置 OAuth 客户端，请参考 README 创建 oauth_clients.local.json 或设置 AGY_* 环境变量";
struct OAuthClient {
    key: &'static str,
    client_id: String,
    client_secret: String,
}

fn oauth_config_paths() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("AGY_OAUTH_CONFIG") {
        return vec![PathBuf::from(path)];
    }
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for ancestor in dir.ancestors().take(5) {
                paths.push(ancestor.join("oauth_clients.local.json"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join("oauth_clients.local.json"));
        if let Some(parent) = cwd.parent() {
            paths.push(parent.join("oauth_clients.local.json"));
        }
    }
    paths
}

fn select_oauth_clients(config: &Value, env: impl Fn(&str) -> Option<String>) -> Vec<OAuthClient> {
    [("antigravity", "AGY_ANTIGRAVITY"), ("gemini-cli", "AGY_GEMINI")]
        .into_iter()
        .filter_map(|(key, prefix)| {
            let env_id = env(&format!("{prefix}_CLIENT_ID"));
            let env_secret = env(&format!("{prefix}_CLIENT_SECRET"));
            let (client_id, client_secret) = if env_id.is_some() || env_secret.is_some() {
                (env_id.unwrap_or_default(), env_secret.unwrap_or_default())
            } else {
                (config[key]["client_id"].as_str().unwrap_or_default().to_string(),
                 config[key]["client_secret"].as_str().unwrap_or_default().to_string())
            };
            let client_id = client_id.trim().to_string();
            let client_secret = client_secret.trim().to_string();
            if client_id.is_empty() || client_secret.is_empty() { return None; }
            Some(OAuthClient { key, client_id, client_secret })
        }).collect()
}

fn oauth_clients() -> Result<&'static [OAuthClient], String> {
    static CLIENTS: OnceLock<Vec<OAuthClient>> = OnceLock::new();
    let clients = CLIENTS.get_or_init(|| {
        let config = oauth_config_paths().into_iter()
            .find(|path| path.is_file())
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null);
        select_oauth_clients(&config, |name| std::env::var(name).ok())
    });
    if clients.is_empty() { Err(OAUTH_CONFIG_ERROR.to_string()) } else { Ok(clients) }
}

fn select_login_client(clients: &[OAuthClient]) -> Result<&OAuthClient, String> {
    clients.iter().find(|client| client.key == "antigravity")
        .ok_or_else(|| OAUTH_CONFIG_ERROR.to_string())
}

fn login_client() -> Result<&'static OAuthClient, String> {
    select_login_client(oauth_clients()?)
}
const LOGIN_SCOPES: &str = "openid https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs";

const NOTCH: [&str; 6] = [
    "#e8a33d", "#6da8e8", "#b78ae0", "#e07b9a", "#6dc8b8", "#c9b458",
];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008 | 0x0000_0200;

// ============================ 路径 ========================================

fn home() -> PathBuf {
    if let Some(dir) = STARTUP_CHECK_DIR.get() {
        return dir.clone();
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into()))
}
fn gemini_dir() -> PathBuf {
    home().join(".gemini")
}
fn live_creds() -> PathBuf {
    gemini_dir().join("oauth_creds.json")
}
fn live_accounts() -> PathBuf {
    gemini_dir().join("google_accounts.json")
}
fn legacy_creds() -> PathBuf {
    home().join(".antigravity").join("oauth_creds.json")
}
fn store_file() -> PathBuf {
    home().join(".agy-switch").join("accounts.json")
}

fn quota_profiles_dir() -> PathBuf {
    store_file().with_file_name("quota-profiles")
}

fn quota_profile_id(account: &Value) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(account["quota_profile"].as_str()?).ok()
}

fn quota_profile_path(profile: uuid::Uuid) -> PathBuf {
    quota_profiles_dir().join(profile.simple().to_string())
}

fn remove_quota_profile(profile: uuid::Uuid) {
    let Ok(root) = quota_profiles_dir().canonicalize() else { return };
    let Ok(directory) = quota_profile_path(profile).canonicalize() else { return };
    if directory.parent() == Some(root.as_path())
        && directory.file_name().and_then(|name| name.to_str()) == Some(profile.simple().to_string().as_str())
    {
        let _ = std::fs::remove_dir_all(directory);
    }
}

const PENDING_QUOTA_PROFILE: &str = ".pending-login";

fn recover_pending_quota_profiles() {
    let Ok(store) = checked_store() else { return };
    let Ok(entries) = std::fs::read_dir(quota_profiles_dir()) else { return };
    for entry in entries.filter_map(Result::ok) {
        let Some(profile) = entry.file_name().to_str().and_then(|value| uuid::Uuid::parse_str(value).ok())
        else { continue };
        let pending = entry.path().join(PENDING_QUOTA_PROFILE);
        if !pending.is_file() { continue; }
        if store["accounts"].as_array().unwrap().iter().any(|a| quota_profile_id(a) == Some(profile)) {
            let _ = std::fs::remove_file(pending);
        } else {
            remove_quota_profile(profile);
        }
    }
}

fn retire_quota_profile(profile: uuid::Uuid) {
    std::thread::spawn(move || {
        let activity = profile_activity(profile);
        let _guard = activity.lock().unwrap_or_else(|e| e.into_inner());
        remove_quota_profile(profile);
        profile_locks().remove(&profile);
    });
}

// 窗口主题/尺寸等偏好（~/.agy-switch/prefs.json）
fn prefs_file() -> PathBuf {
    home().join(".agy-switch").join("prefs.json")
}

fn load_prefs() -> Value {
    read_json(&prefs_file()).unwrap_or_else(|| json!({}))
}

fn prefs_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn save_prefs_key_result(key: &str, v: Value) -> Result<(), String> {
    let _guard = prefs_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut p = read_prefs_for_update(&prefs_file())?;
    if !p.is_object() { p = json!({}); }
    p[key] = v;
    atomic_write_json(&prefs_file(), &p)
}

fn read_prefs_for_update(path: &Path) -> Result<Value, String> {
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| format!("无法解析偏好文件: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(format!("无法读取偏好文件: {e}")),
    }
}

fn save_prefs_key(key: &str, v: Value) {
    let _ = save_prefs_key_result(key, v);
}

fn normalize_account_order(store: &Value, requested: &Value, preferred: &Value) -> Vec<String> {
    let live: Vec<String> = store["accounts"].as_array().into_iter().flatten()
        .filter_map(|a| a["id"].as_str()).filter(|id| !id.is_empty())
        .map(str::to_owned).collect();
    let mut result = Vec::new();
    for id in requested.as_array().into_iter().flatten()
        .chain(preferred.as_array().into_iter().flatten())
        .filter_map(Value::as_str).chain(live.iter().map(String::as_str)) {
        if live.iter().any(|v| v == id) && !result.iter().any(|v| v == id) {
            result.push(id.to_owned());
        }
    }
    result
}

fn save_account_order_at(path: &Path, store: &Value, requested: &Value) -> Result<Vec<String>, String> {
    let _guard = prefs_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut p = read_prefs_for_update(path)?;
    if !p.is_object() { p = json!({}); }
    let order = normalize_account_order(store, requested, &p["account_order"]);
    p["account_order"] = json!(order);
    atomic_write_json(path, &p)?;
    Ok(order)
}

fn save_account_order(store: &Value, requested: &Value) -> Result<Vec<String>, String> {
    save_account_order_at(&prefs_file(), store, requested)
}

fn lock_store() -> MutexGuard<'static, ()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
}

static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

// ============================ 托盘 =========================================

fn build_tray_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    let en = load_prefs().get("lang").and_then(|v| v.as_str()) == Some("en");
    let (s_show, s_quit, s_switch, s_start, s_stop, s_restart) = if en {
        ("Show Main Window", "Quit", "Switch Account", "Start Antigravity", "Close Antigravity", "Restart Antigravity")
    } else {
        ("显示主窗口", "退出", "切换账号", "启动 Antigravity", "关闭 Antigravity", "重启 Antigravity")
    };
    let show = MenuItem::with_id(app, "show", s_show, true, None::<&str>)?;
    let start = MenuItem::with_id(app, "start_ide", s_start, true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "stop_ide", s_stop, true, None::<&str>)?;
    let restart = MenuItem::with_id(app, "restart_ide", s_restart, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", s_quit, true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let sep3 = PredefinedMenuItem::separator(app)?;

    // 账号快捷切换子菜单（● 当前 / ○ 其他）
    let sub = Submenu::with_id(app, "accounts", s_switch, true)?;
    let store = load_store();
    let current_id = ide_current_creds().ok()
        .and_then(|native| current_account_id(&store, &[native, read_live_creds()])).unwrap_or("");
    let mut accounts = store["accounts"].as_array().cloned().unwrap_or_default();
    let order = normalize_account_order(&store, &Value::Null, &load_prefs()["account_order"]);
    accounts.sort_by_key(|acc| {
        let id = acc["id"].as_str().unwrap_or("");
        (id != current_id, order.iter().position(|v| v == id).unwrap_or(usize::MAX))
    });
    for acc in accounts {
        let id = acc["id"].as_str().unwrap_or("").to_string();
        let name = account_title(&acc);
        if id.is_empty() {
            continue;
        }
        let mark = if id == current_id { "● " } else { "○ " };
        let item = MenuItem::with_id(app, &format!("acc:{id}"), &format!("{mark}{name}"), true, None::<&str>)?;
        sub.append(&item)?;
    }

    Menu::with_items(app, &[&sub, &sep1, &start, &stop, &restart, &sep2, &show, &sep3, &quit])
}

/// 库变更后刷新托盘菜单（未建托盘/网页版时静默跳过）
fn refresh_tray() {
    if let Some(app) = APP_HANDLE.get() {
        if let Ok(menu) = build_tray_menu(app) {
            if let Some(tray) = app.tray_by_id("main") {
                let _ = tray.set_menu(Some(menu));
            }
        }
    }
}

fn app_log(msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home().join(".agy-switch").join("app.log"))
    {
        use std::io::Write;
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "[{now}] {msg}");
    }
}

fn show_main_window(app: &tauri::AppHandle) {
    if STARTUP_CHECK_DIR.get().is_some() {
        app_log("Startup check received a wake request without showing or focusing a window");
        return;
    }
    app_log("show_main_window called");
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_always_on_top(true);
        let _ = w.set_focus();
        let _ = w.set_always_on_top(false);
        app_log("show_main_window: window raised and focused");
    } else {
        app_log("show_main_window: 'main' window not found");
    }
}

/// 按账号 id 执行切换（REST 与托盘菜单共用）
fn do_switch_by_id(id: &str) -> Result<Option<String>, String> {
    let _switch = SwitchIntent::begin(id)?;
    let binding = {
        let _guard = lock_store();
        let store = checked_store()?;
        let idx = find_idx(&store, id).ok_or("账号不存在")?;
        quota_profile_id(&store["accounts"][idx])
    };
    let activity = binding.map(profile_activity);
    let mut guard = activity.as_ref().map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
    if let (Some(profile), Some(state)) = (binding, guard.as_deref_mut()) {
        if !can_reuse_login(id, profile, state)? {
            let view = refresh_profile_quota(id, profile, state).map_err(|(_, error)| error)?;
            if view["quota"]["error_code"] == "VALIDATION_REQUIRED" {
                return Err("请先在此账号卡片完成 Google 验证，再切换账号".into());
            }
        }
    }
    let prev = {
        let _login = CLI_LOGIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = lock_store();
        let mut store = checked_store()?;
        let idx = find_idx(&store, id).ok_or("账号不存在")?;
        let mut acc = store["accounts"][idx].clone();
        if quota_profile_id(&acc) != binding {
            return Err("切换期间账号授权已改变，请重试".into());
        }
        if let Some(profile) = binding {
            let email = login_email(&acc).ok_or("无法核对目标邮箱")?;
            let path = quota_profile_path(profile);
            let raw = official_quota::login_for_switch(&path, email)?;
            if let Some(check) = guard.as_ref().and_then(|state| state.verified.as_ref()) {
                if official_quota::login_revision(&path).as_ref() != Some(&check.revision) {
                    return Err("登录文件已更新，请重新切换".into());
                }
            }
            acc["creds"] = ide_creds_from_blob(&raw).ok_or("独立登录身份不一致，请重新授权")?;
        } else if acc["creds"]["_client_key"].is_string() && !acc["creds"]["_ide_blob"].is_string() {
            return Err("请从账号菜单完成「授权额度查询」后再切换，旧 OAuth 登录无法用于官方客户端".into());
        }
        switch_to(&mut store, &acc)
    };
    refresh_tray();
    prev
}

fn can_reuse_login(id: &str, profile: uuid::Uuid, activity: &ProfileActivity) -> Result<bool, String> {
    let Some(check) = activity.verified.as_ref() else { return Ok(false) };
    if !check.matches(id, profile) { return Ok(false); }
    let path = quota_profile_path(profile);
    let _guard = lock_store();
    let store = checked_store()?;
    let index = verified_profile_index(&store, id, profile).map_err(|(_, error)| error)?;
    let account = &store["accounts"][index];
    if !quota_finished_after(&account["quota"], &Value::Null) { return Ok(false); }
    let email = login_email(account).ok_or("无法核对目标邮箱")?;
    let raw = official_quota::login_for_switch(&path, email)?;
    Ok(ide_creds_from_blob(&raw).and_then(|login| login["expiry_date"].as_i64())
        .is_some_and(|expiry| expiry > now_ms() + 90_000))
}

fn http_client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(25))
            .build()
            .expect("http client")
    })
}

// ==================== IDE 凭据（Windows 凭据管理器 keyring） ================
// The shared App/CLI login supersedes the legacy slot even when both exist.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoginSlot { Unified, Legacy }

impl LoginSlot {
    fn user(self) -> &'static str {
        match self {
            Self::Unified => "antigravity-unified",
            Self::Legacy => "antigravity",
        }
    }

    fn target(self) -> Vec<u16> {
        format!("gemini:{}", self.user()).encode_utf16().chain([0]).collect()
    }
}

struct NativeLogin {
    slot: LoginSlot,
    blob: String,
    revision: u64,
}

const CRED_TYPE_GENERIC: u32 = 1;
const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;

fn preferred_login(read: impl Fn(LoginSlot) -> Result<Option<NativeLogin>, String>) -> Result<Option<NativeLogin>, String> {
    match read(LoginSlot::Unified)? {
        Some(login) => Ok(Some(login)),
        None => read(LoginSlot::Legacy),
    }
}

fn keyring_read_entry(slot: LoginSlot) -> Result<Option<NativeLogin>, String> {
    unsafe {
        let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
        let target = slot.target();
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) { return Ok(None); }
            return Err(format!("无法读取 Antigravity 登录：{error}"));
        }
        if ptr.is_null() { return Err("Antigravity 登录不可用".into()); }
        let blob = ((*ptr).CredentialBlobSize, (*ptr).CredentialBlob);
        let written = (*ptr).LastWritten;
        let revision = (u64::from(written.dwHighDateTime) << 32) | u64::from(written.dwLowDateTime);
        let out = if blob.0 > 0 && !blob.1.is_null() {
            let bytes = std::slice::from_raw_parts(blob.1, blob.0 as usize);
            String::from_utf8(bytes.to_vec()).ok().map(|blob| NativeLogin { slot, blob, revision })
        } else {
            None
        };
        CredFree(ptr as *const _);
        out.map(Some).ok_or_else(|| "Antigravity 登录格式无法识别".into())
    }
}

fn keyring_write_blob(slot: LoginSlot, blob: &str) -> Result<(), String> {
    unsafe {
        let mut data = blob.as_bytes().to_vec();
        let target = slot.target();
        let user: Vec<u16> = slot.user().encode_utf16().chain([0]).collect();
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_ptr() as *mut u16,
            Comment: std::ptr::null_mut(),
            LastWritten: std::mem::zeroed(),
            CredentialBlobSize: data.len() as u32,
            CredentialBlob: data.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_ptr() as *mut u16,
        };
        if CredWriteW(&cred, 0) == 0 {
            return Err(format!(
                "写入凭据管理器失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

fn decode_id_token_email(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let v: Value = serde_json::from_slice(&payload).ok()?;
    v.get("email").and_then(|e| e.as_str()).map(String::from)
}

/// keyring blob -> 工具内部凭据形状（保留原始 blob 用于字节级还原）
fn ide_creds_from_blob(blob: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(blob).ok()?;
    let tok = v.get("token")?;
    // Both layouts exist: native snapshots can keep id_token at the root,
    // while our refreshed credentials put it inside token. Keep either form.
    let identity = [v.get("id_token"), tok.get("id_token")].into_iter().flatten()
        .filter_map(Value::as_str)
        .find_map(|id_token| decode_id_token_email(id_token)
            .filter(|email| !email.trim().is_empty())
            .map(|email| (id_token, email)));
    let email = v["id_token_email"].as_str().map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| identity.as_ref().map(|(_, email)| email.as_str())).unwrap_or_default();
    if identity.as_ref().is_some_and(|(_, jwt_email)| !jwt_email.eq_ignore_ascii_case(email)) {
        return None;
    }
    let expiry_ms = tok
        .get("expiry")
        .and_then(|e| e.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis());
    let mut creds = json!({
        "access_token": tok.get("access_token").cloned().unwrap_or(json!("")),
        "refresh_token": tok.get("refresh_token").cloned().unwrap_or(json!("")),
        "token_type": tok.get("token_type").cloned().unwrap_or(json!("Bearer")),
        "expiry_date": expiry_ms.unwrap_or(0),
        "email": email,
        "plan_type": "",
        "_source": "ide",
        "_ide_blob": blob,
    });
    if let Some((id_token, _)) = identity {
        creds["id_token"] = json!(id_token);
    }
    Some(creds)
}

fn store_find_by_refresh(store: &Value, rt: &str) -> Option<usize> {
    if rt.is_empty() {
        return None;
    }
    store["accounts"].as_array()?.iter().position(|x| {
        x.get("creds")
            .and_then(|c| c.get("refresh_token"))
            .and_then(|v| v.as_str())
            == Some(rt)
    })
}

/// 凭据 -> keyring blob。fresh=true 时强制用当前 token 重建（刷新后），
/// 否则若带有收编时的原始 blob 则原样返回（切换时字节级保真）。
fn blob_from_creds(creds: &Value, fresh: bool) -> String {
    if !fresh {
        if let Some(b) = creds.get("_ide_blob").and_then(|v| v.as_str()) {
            return b.to_string();
        }
    }
    let expiry = creds
        .get("expiry_date")
        .and_then(|v| v.as_i64())
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| d.with_timezone(&chrono::Local).to_rfc3339_opts(SecondsFormat::Micros, false))
        .unwrap_or_default();
    let mut token = json!({
        "access_token": creds.get("access_token").cloned().unwrap_or(json!("")),
        "token_type": creds.get("token_type").cloned().unwrap_or(json!("Bearer")),
        "refresh_token": creds.get("refresh_token").cloned().unwrap_or(json!("")),
        "expiry": expiry,
    });
    if let Some(idt) = creds.get("id_token") {
        if !idt.is_null() && idt.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
            token["id_token"] = idt.clone();
        }
    }
    json!({"auth_method": "consumer", "token": token}).to_string()
}

fn switch_blob(acc: &Value, slot: LoginSlot) -> Result<String, String> {
    let creds = &acc["creds"];
    let raw = blob_from_creds(creds, false);
    let parsed = ide_creds_from_blob(&raw).ok_or("账号登录快照无效，请重新登录")?;
    let email = login_email(acc).or_else(|| login_email(creds)).or_else(|| login_email(&parsed));
    if let Some(expected) = email {
        if [login_email(creds), login_email(&parsed)].into_iter().flatten()
            .any(|actual| !actual.eq_ignore_ascii_case(expected))
        {
            return Err("账号存档与登录邮箱不一致，已停止切换".into());
        }
    }
    if !same_refresh_token(acc, &parsed) {
        return Err("登录快照与账号存档不匹配或缺少续期凭据，请重新登录".into());
    }
    let mut native: Value = serde_json::from_str(&raw).map_err(|_| "账号登录快照无效")?;
    if slot == LoginSlot::Legacy {
        if native["unified"] != true { return Ok(raw); }
        let fields = native.as_object_mut().ok_or("账号登录快照无效")?;
        fields.remove("unified");
        fields.remove("writer_id");
        return Ok(native.to_string());
    }
    let email = email.ok_or("无法核对统一登录的账号邮箱，请重新登录")?;
    native["unified"] = json!(true);
    native["id_token_email"] = json!(email);
    Ok(native.to_string())
}

fn ide_current_creds() -> Result<Option<Value>, String> {
    preferred_login(keyring_read_entry)?.as_ref().map(resolve_native_login).transpose()
}

fn resolve_native_login(entry: &NativeLogin) -> Result<Value, String> {
    let mut creds = ide_creds_from_blob(&entry.blob).ok_or("Antigravity 登录快照无效或身份冲突")?;
    let mut email = creds["email"].as_str().filter(|s| !s.is_empty()).map(String::from);
    if email.is_none() {
        let rt = creds["refresh_token"].as_str().unwrap_or("");
        let store = load_store();
        if let Some(i) = store_find_by_refresh(&store, rt) {
            email = store["accounts"][i]
                .get("email")
                .and_then(|e| e.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            if creds["plan_type"].as_str().unwrap_or("").is_empty() {
                if let Some(pt) = store["accounts"][i].get("plan_type").and_then(|v| v.as_str()) {
                    creds["plan_type"] = json!(pt);
                }
            }
        }
    }
    if email.is_none() {
        let at = creds["access_token"].as_str().unwrap_or("");
        if !at.is_empty() {
            email = fetch_email(at);
        }
    }
    let email = email.filter(|s| !s.trim().is_empty()).ok_or("无法识别当前 Antigravity 登录，请在官方应用确认账号")?;
    creds["email"] = json!(email);
    Ok(creds)
}

// ============================ 文件与存储 ===================================

fn read_json(p: &Path) -> Option<Value> {
    std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// 临时文件 + 原子替换，绝不写坏凭据文件
fn atomic_write_json(p: &Path, v: &Value) -> Result<(), String> {
    let dir = p.parent().ok_or("路径无父目录")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
    let tmp = dir.join(format!(".{}.tmp-{}", name, uuid::Uuid::new_v4().simple()));
    let data = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())
}

// Account archive failures must never be interpreted as an empty library.
fn load_store_at(path: &Path, prefs: &Path) -> Result<Value, String> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Recognize common backup names, including timestamped snapshots.
            let dir = path.parent().ok_or("账号库路径无父目录")?;
            match std::fs::read_dir(dir) {
                Ok(entries) => for entry in entries {
                    let entry = entry.map_err(|e| format!("无法检查账号库备份: {e}"))?;
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.starts_with("accounts.") || name.starts_with(".accounts.json.tmp-") {
                        return Err("账号库缺失，但存在备份；已停止写入，请先恢复账号库".into());
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(e) => return Err(format!("无法检查账号库备份: {e}")),
            }
            let p = read_prefs_for_update(prefs)?;
            if !p.is_object() || p.get("account_order").is_some_and(|v| !v.is_array()) {
                return Err("账号排序格式异常，无法确认账号库是否为新建".into());
            }
            if p["account_order"].as_array().is_some_and(|a| !a.is_empty()) {
                return Err("账号库缺失，但偏好记录了历史账号；已停止写入，请先恢复账号库".into());
            }
            return Ok(json!({"version": 1, "current_id": null, "accounts": []}));
        },
        Err(e) => return Err(format!("无法读取账号库，已停止写入: {e}")),
    };
    let store: Value = serde_json::from_slice(&data).map_err(|e| format!("账号库 JSON 无效，已停止写入: {e}"))?;
    let valid = store.is_object()
        && store.get("accounts").and_then(Value::as_array).is_some_and(|accounts|
            accounts.iter().all(|a| a.is_object() && a.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty()) && a.get("creds").is_some_and(Value::is_object)))
        && store.get("current_id").is_some_and(|v| v.is_null() || v.is_string());
    if !valid { return Err("账号库结构无效，已停止写入，请先恢复账号库".into()); }
    Ok(store)
}

fn checked_store() -> Result<Value, String> { load_store_at(&store_file(), &prefs_file()) }

fn load_store() -> Value {
    // Read-only callers such as the tray may show no entries on error. API and
    // every mutation check the error explicitly before using this fallback.
    checked_store().unwrap_or_else(|_| json!({"version": 1, "current_id": null, "accounts": []}))
}

fn save_store_at(path: &Path, prefs: &Path, store: &Value) -> Result<(), String> {
    let previous = load_store_at(path, prefs)?;
    // Keep a last-known-good copy before replacing an existing archive.
    if path.exists() { atomic_write_json(&path.with_extension("json.bak"), &previous)?; }
    atomic_write_json(path, store)
}
fn save_store(store: &Value) -> Result<(), String> {
    save_store_at(&store_file(), &prefs_file(), store)
}

fn find_idx(store: &Value, id: &str) -> Option<usize> {
    store["accounts"]
        .as_array()?
        .iter()
        .position(|a| a.get("id").and_then(|v| v.as_str()) == Some(id))
}

fn clean_creds(creds: &Value) -> Value {
    match creds {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| !k.starts_with('_'))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn read_live_creds() -> Option<Value> {
    read_json(&live_creds())
}

fn live_email() -> Option<String> {
    read_live_creds().and_then(|c| {
        c.get("email")
            .and_then(|e| e.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

// Old desktop archives used "账号 N" for an unspecified label. Resolve that
// placeholder for display only, without rewriting the archive on startup.
fn account_title(account: &Value) -> &str {
    let label = account["label"].as_str().unwrap_or("").trim();
    let numbered = label.strip_prefix("账号 ").is_some_and(|n|
        !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()));
    if label.is_empty() || (numbered && account["custom_label"] != true) {
        return login_email(account).unwrap_or(label);
    }
    label
}

/// 按 email 去重地把一份凭据收入账号库，返回账号
fn upsert_account(store: &mut Value, creds: Value, label: Option<&str>) -> Value {
    let label = label.map(str::trim).filter(|s| !s.is_empty());
    let email = creds
        .get("email")
        .and_then(|e| e.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let accounts = store["accounts"].as_array_mut().expect("accounts array");
    let mut found: Option<usize> = None;
    if !email.is_empty() {
        for (i, a) in accounts.iter().enumerate() {
            if a.get("email").and_then(|e| e.as_str()) == Some(email.as_str()) {
                found = Some(i);
                break;
            }
        }
    }
    match found {
        Some(i) => {
            let a = &mut accounts[i];
            a["creds"] = creds.clone();
            if let Some(pt) = creds.get("plan_type").and_then(|v| v.as_str()) {
                if !pt.is_empty() {
                    a["plan_type"] = json!(pt);
                }
            }
            if let Some(l) = label {
                a["label"] = json!(l);
                a["custom_label"] = json!(true);
            }
            a.clone()
        }
        None => {
            let n = accounts.len();
            let id = {
                let u = uuid::Uuid::new_v4().simple().to_string();
                u[..8].to_string()
            };
            let title = label.map(str::to_owned).unwrap_or_else(|| {
                if email.is_empty() { format!("账号 {}", n + 1) } else { email.clone() }
            });
            let acc = json!({
                "id": id,
                "label": title,
                "custom_label": label.is_some(),
                "email": if email.is_empty() { Value::Null } else { json!(email) },
                "plan_type": creds.get("plan_type").cloned().unwrap_or(json!("")),
                "added_at": now_iso(),
                "notch": NOTCH[n % NOTCH.len()],
                "creds": creds,
                "quota": Value::Null,
            });
            accounts.push(acc.clone());
            acc
        }
    }
}

// ============================ Google OAuth ================================

fn fetch_email(token: &str) -> Option<String> {
    http_client()
        .get(USERINFO_URL)
        .timeout(Duration::from_secs(15))
        .bearer_auth(token)
        .send()
        .ok()?
        .json::<Value>()
        .ok()?
        .get("email")
        .and_then(|e| e.as_str())
        .map(String::from)
}

// ============================ 切换 ========================================

// Keep originals in memory until the native login, compatibility files and
// archive agree. Never roll back over an independent sign-in by another client.
struct LoginFile {
    path: PathBuf,
    before: Option<Value>,
    after: Value,
}

impl LoginFile {
    fn prepare(path: PathBuf, after: Value) -> Result<Self, String> {
        let before = if path.try_exists().map_err(|e| e.to_string())? {
            Some(read_json(&path).ok_or("无法读取原登录文件，已停止切换")?)
        } else { None };
        Ok(Self { path, before, after })
    }

    fn restore(&self) -> Result<(), String> {
        if read_json(&self.path).as_ref() != Some(&self.after) {
            return Err("登录文件已被其他程序更新".into());
        }
        match &self.before {
            Some(value) => atomic_write_json(&self.path, value),
            None => std::fs::remove_file(&self.path).map_err(|e| e.to_string()),
        }
    }
}

fn restore_native(slot: LoginSlot, before: Option<&NativeLogin>, written: &str) -> Result<(), String> {
    if !keyring_read_entry(slot)?.is_some_and(|entry| entry.blob == written) {
        return Err("原生登录已被其他程序更新".into());
    }
    if let Some(original) = before { return keyring_write_blob(slot, &original.blob); }
    if unsafe { CredDeleteW(slot.target().as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        return Err("无法撤销新建的登录记录".into());
    }
    Ok(())
}

fn switch_to(store: &mut Value, acc: &Value) -> Result<Option<String>, String> {
    let original = preferred_login(keyring_read_entry)?;
    let slot = original.as_ref().map(|entry| entry.slot).unwrap_or(LoginSlot::Unified);
    let target = switch_blob(acc, slot)?;
    // Clients migrating from legacy storage can still read the old entry at
    // startup. Write both formats from the same validated login.
    let mut changes = vec![(slot, original.as_ref(), target)];
    let legacy;
    if slot == LoginSlot::Unified {
        legacy = keyring_read_entry(LoginSlot::Legacy)?;
        changes.push((LoginSlot::Legacy, legacy.as_ref(), switch_blob(acc, LoginSlot::Legacy)?));
    }
    let current = original.as_ref().map(resolve_native_login).transpose()?;
    let prev = current.as_ref().and_then(login_email).map(str::to_owned).or_else(live_email);
    let clean = clean_creds(&acc["creds"]);
    let mut files = vec![LoginFile::prepare(live_creds(), clean.clone())?];
    for login in [current.as_ref(), files[0].before.as_ref()].into_iter().flatten() {
        if login_email(login).is_some() && !same_refresh_token(acc, login) {
            reconcile_snapshot_account(store, login.clone(), None)
                .ok_or("无法安全保存当前登录，请核对账号后重试")?;
        }
    }
    if legacy_creds().exists() {
        files.push(LoginFile::prepare(legacy_creds(), clean)?);
    }
    if live_accounts().exists() {
        if let Some(email) = login_email(acc) {
            let mut file = LoginFile::prepare(live_accounts(), Value::Null)?;
            let mut accounts = file.before.clone().filter(Value::is_object).ok_or("无法读取活动账号记录")?;
            accounts["active"] = json!(email);
            file.after = accounts;
            files.push(file);
        }
    }
    let revision = |entry: &NativeLogin| (entry.slot, entry.revision);
    if preferred_login(keyring_read_entry)?.as_ref().map(revision) != original.as_ref().map(revision) {
        return Err("登录状态已改变，请重试切换".into());
    }
    let mut native_written = 0;
    let mut written = 0;
    let commit = (|| -> Result<(), String> {
        for (key, before, value) in &changes {
            if keyring_read_entry(*key)?.as_ref().map(revision) != before.map(revision) {
                return Err("登录状态已改变，请重试切换".into());
            }
            keyring_write_blob(*key, value)?;
            native_written += 1;
        }
        for file in &files {
            if file.path.try_exists().map_err(|e| e.to_string())? != file.before.is_some()
                || read_json(&file.path) != file.before
            {
                return Err("登录文件已被其他程序更新，请重试".into());
            }
            atomic_write_json(&file.path, &file.after)?;
            written += 1;
        }
        for (key, _, value) in &changes {
            let actual = keyring_read_entry(*key)?.ok_or("未读取到切换后的登录")?;
            if actual.blob != *value {
                return Err("Antigravity 登录回读不一致，请重新切换".into());
            }
        }
        store["current_id"] = acc["id"].clone();
        save_store(store)
    })();
    if let Err(error) = commit {
        let mut restored = true;
        for file in files[..written].iter().rev() {
            restored &= file.restore().is_ok();
        }
        for (key, before, value) in changes[..native_written].iter().rev() {
            restored &= restore_native(*key, *before, value).is_ok();
        }
        if !restored { return Err(format!("{error}。登录状态有变化，请核对当前账号")); }
        return Err(error);
    }
    Ok(prev)
}

// ============================ IDE 进程 ====================================

fn find_ide_exe() -> Option<PathBuf> {
    if let Some(custom) = load_prefs().get("ide_path").and_then(|v| v.as_str()) {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let la = std::env::var("LOCALAPPDATA").ok()?;
    [
        PathBuf::from(&la).join(r"Programs\Antigravity\Antigravity.exe"),
        PathBuf::from(r"C:\Program Files\Antigravity\Antigravity.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Antigravity\Antigravity.exe"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

fn ide_running() -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq Antigravity.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_uppercase().contains("ANTIGRAVITY.EXE"))
        .unwrap_or(false)
}

fn start_ide() -> (bool, String) {
    let Some(exe) = find_ide_exe() else {
        return (false, "未找到 Antigravity.exe，请在设置中指定程序路径".into());
    };
    if ide_running() {
        return (true, "Antigravity 已经在运行中".into());
    }
    let spawned = std::process::Command::new(&exe)
        .current_dir(exe.parent().unwrap_or(Path::new(".")))
        .creation_flags(DETACHED_PROCESS)
        .spawn();
    match spawned {
        Ok(_) => (true, "Antigravity 已启动".into()),
        Err(e) => (false, format!("启动失败: {e}")),
    }
}

fn stop_ide() -> (bool, String) {
    if !ide_running() {
        return (true, "Antigravity 当前未在运行".into());
    }
    let out = std::process::Command::new("taskkill")
        .args(["/F", "/IM", "Antigravity.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(_) => (true, "Antigravity 已关闭".into()),
        Err(e) => (false, format!("关闭失败: {e}")),
    }
}

fn restart_ide() -> (bool, String) {
    let Some(exe) = find_ide_exe() else {
        return (false, "未找到 Antigravity.exe，请在设置中指定程序路径".into());
    };
    if ide_running() {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "Antigravity.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        std::thread::sleep(Duration::from_millis(1500));
    }
    let spawned = std::process::Command::new(&exe)
        .current_dir(exe.parent().unwrap_or(Path::new(".")))
        .creation_flags(DETACHED_PROCESS)
        .spawn();
    match spawned {
        Ok(_) => (true, "Antigravity 已重启".into()),
        Err(e) => (false, format!("启动失败: {e}")),
    }
}

fn browse_ide_exe() -> Option<String> {
    let script = r#"[System.Reflection.Assembly]::LoadWithPartialName('System.Windows.Forms') | Out-Null; $f = New-Object System.Windows.Forms.OpenFileDialog; $f.Filter = 'Antigravity (Antigravity.exe)|Antigravity.exe|Executable (*.exe)|*.exe|All Files (*.*)|*.*'; $f.Title = '选择 Antigravity.exe 程序文件'; if ($f.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Write-Output $f.FileName }"#;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() { None } else { Some(path) }
}

// ============================ 视图 ========================================

// Challenge links belong to one account and one query. Never add them to the
// archive, its backup or the app log. A refresh can obtain a new link after exit.
fn verification_links() -> MutexGuard<'static, HashMap<String, (i64, String)>> {
    static LINKS: OnceLock<Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();
    LINKS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}

fn verification_url(acc: &Value) -> Option<String> {
    let quota = &acc["quota"];
    if quota["http_status"] != 403 || quota["error_code"] != "VALIDATION_REQUIRED" {
        return None;
    }
    if let Some(checked) = quota["checked_at_ms"].as_i64() {
        let links = verification_links();
        let (issued, url) = links.get(acc["id"].as_str()?)?;
        return (*issued == checked).then(|| url.clone());
    }
    quota["validation_url"].as_str().and_then(cloud_code_error::google_validation_url)
}

fn account_view(acc: &Value, current_id: &str) -> Value {
    let q = acc.get("quota").cloned().unwrap_or(Value::Null);
    // Older official_cli snapshots copied the previous plan into "tier" even
    // when the new report did not identify a subscription.
    let tier = if q["source"] == "official_cli" {
        q["reported_tier"].as_str()
    } else {
        q["tier"].as_str().filter(|s| !s.is_empty()).or_else(|| acc["plan_type"].as_str())
    }.unwrap_or("");
    json!({
        "id": acc.get("id").cloned().unwrap_or(Value::Null),
        "label": account_title(acc),
        "email": acc.get("email").cloned().unwrap_or(Value::Null),
        "plan_type": acc.get("plan_type").cloned().unwrap_or(json!("")),
        "notch": acc.get("notch").cloned().unwrap_or(json!("#e8a33d")),
        "added_at": acc.get("added_at").cloned().unwrap_or(Value::Null),
        "current": acc.get("id").and_then(|v| v.as_str()) == Some(current_id),
        "quota_authorized": quota_profile_id(acc).is_some(),
        "quota": {
            "fetched_at": q.get("fetched_at").cloned().unwrap_or(Value::Null),
            "checked_at_ms": q["checked_at_ms"],
            "tier_checked_at_ms": q["tier_checked_at_ms"],
            "tier": tier,
            "summary_kind": q["summary_kind"],
            "notices": q["notices"],
            "error": q.get("error").cloned().unwrap_or(json!("")),
            "error_code": q.get("error_code").and_then(Value::as_str).unwrap_or(""),
            "http_status": q.get("http_status").and_then(Value::as_u64),
            "validation_url": verification_url(acc).unwrap_or_default(),
            "groups": q.get("groups").cloned().unwrap_or(json!([])),
        },
    })
}

fn state_view() -> Value {
    if STARTUP_CHECK_DIR.get().is_some() {
        return json!({
            "live_email": null, "ide_email": null, "creds_email": null,
            "ide_running": false, "ide_path": "", "creds_path": "",
            "current_id": null, "accounts": [], "account_order": [], "quota_profiles_supported": true,
        });
    }
    let store = match checked_store() {
        Ok(store) => store,
        Err(error) => return json!({"error": error}),
    };
    let native = ide_current_creds();
    let readable = native.is_ok();
    let logins = [native.ok().flatten(), read_live_creds()];
    let ide_em = logins[0].as_ref().and_then(login_email);
    let file_em = logins[1].as_ref().and_then(login_email);
    let cur_email = if readable { ide_em.or(file_em) } else { None };
    let current_id = if readable { current_account_id(&store, &logins) } else { None };
    json!({
        "live_email": cur_email,
        "ide_email": ide_em,
        "creds_email": file_em,
        "ide_running": ide_running(),
        "ide_path": find_ide_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        "creds_path": live_creds().to_string_lossy(),
        "current_id": current_id,
        "quota_profiles_supported": true,
        "account_order": normalize_account_order(&store, &Value::Null, &load_prefs()["account_order"]),
        "accounts": store["accounts"]
            .as_array()
            .map(|a| a.iter().map(|acc| account_view(acc, current_id.unwrap_or(""))).collect::<Vec<_>>())
            .unwrap_or_default(),
    })
}

// ============================ OAuth 登录 ===================================

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn oauth_start() -> Result<String, String> {
    let client = login_client()?;
    let listener = bind_loopback(8792..=8801)
        .map_err(|e| format!("无法绑定本地 OAuth 回调端口（已尝试系统分配端口）：{e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    app_log(&format!("OAuth callback bound to 127.0.0.1:{port}"));
    let state = {
        let u = uuid::Uuid::new_v4().simple().to_string();
        u[..16].to_string()
    };
    let redirect_uri = format!("http://localhost:{port}/callback");
    let qs = [
        ("client_id", client.client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("response_type", "code"),
        ("scope", LOGIN_SCOPES),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("include_granted_scopes", "true"),
        ("state", state.as_str()),
    ]
    .map(|(k, v)| format!("{k}={}", percent_encode(v)))
    .join("&");
    let auth_url = format!("{AUTH_URL}?{qs}");
    let st = state.clone();
    std::thread::spawn(move || oauth_callback_server(listener, st, redirect_uri));
    Ok(auth_url)
}

fn oauth_callback_server(listener: TcpListener, state: String, redirect_uri: String) {
    for stream in listener.incoming().flatten() {
        if handle_oauth_conn(stream, &state, &redirect_uri) {
            break;
        }
    }
}

fn write_page(stream: &mut TcpStream, ok: bool, text: &str) {
    let icon = if ok { "✓" } else { "✕" };
    let color = if ok { "#2f9e4d" } else { "#d64545" };
    let body = format!(
        "<!DOCTYPE html><meta charset='utf-8'><title>AGY·SWITCH</title><style>\
body{{margin:0;background:#f7f7f4;color:#26251f;font-family:'Segoe UI','Microsoft YaHei UI',sans-serif;\
display:flex;align-items:center;justify-content:center;height:100vh}}\
.sub{{color:#8f8d82;font-size:13px}}\
@media (prefers-color-scheme:dark){{\
body{{background:#16171b;color:#e9e7e1}}.sub{{color:#838794}}}}\
</style>\
<div style='text-align:center'><div style='font-size:52px;color:{color}'>{icon}</div>\
<p style='font-size:17px'>{text}</p>\
<p class='sub'>可关闭此窗口，回到 AGY·SWITCH 查看账号列表</p></div>"
    );
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// 返回 true 表示 OAuth 流程结束（成功或失败），监听器可以退出
fn handle_oauth_conn(mut stream: TcpStream, state: &str, redirect_uri: &str) -> bool {
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf).unwrap_or(0);
    let req = String::from_utf8_lossy(&buf[..n]).to_string();
    let line = req.lines().next().unwrap_or("");
    let target = line.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if !path.starts_with("/callback") {
        write_page(&mut stream, false, "无效回调");
        return false;
    }
    let params = parse_query(query);
    if params.get("state").map(String::as_str) != Some(state) {
        write_page(&mut stream, false, "state 校验失败，请重试");
        return true;
    }
    if let Some(e) = params.get("error") {
        write_page(&mut stream, false, &format!("授权被取消: {e}"));
        return true;
    }
    let code = params.get("code").cloned().unwrap_or_default();
    match exchange_and_store(&code, redirect_uri) {
        Ok(email) => write_page(&mut stream, true, &format!("登录成功：{email}")),
        Err(e) => write_page(&mut stream, false, &format!("登录失败: {e}")),
    }
    true
}

fn exchange_and_store(code: &str, redirect_uri: &str) -> Result<String, String> {
    checked_store()?;
    let client = login_client()?;
    let tok: Value = http_client()
        .post(TOKEN_URL)
        .header("User-Agent", UA)
        .form(&[
            ("code", code),
            ("client_id", client.client_id.as_str()),
            ("client_secret", client.client_secret.as_str()),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| format!("授权码换取失败: {e}"))?
        .json()
        .map_err(|e| e.to_string())?;
    let refresh = tok
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("未返回 refresh_token（请先在该账号下移除本应用授权后重试）")?;
    let access = tok["access_token"].as_str().unwrap_or_default();
    let email = fetch_email(access).unwrap_or_default();
    let exp = tok.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let mut creds = json!({
        "access_token": access,
        "refresh_token": refresh,
        "token_type": tok.get("token_type").cloned().unwrap_or(json!("Bearer")),
        "expiry_date": now_ms() + exp * 1000,
        "scope": tok.get("scope").cloned().unwrap_or(json!(LOGIN_SCOPES)),
        "email": email,
        "_client_key": client.key,
    });
    if let Some(idt) = tok.get("id_token") {
        if !idt.is_null() {
            creds["id_token"] = idt.clone();
        }
    }
    let _guard = lock_store();
    let mut store = checked_store()?;
    upsert_account(&mut store, creds, None);
    save_store(&store)?;
    Ok(if email.is_empty() { "账号已添加".into() } else { email })
}

fn login_email(login: &Value) -> Option<&str> {
    login["email"].as_str().map(str::trim).filter(|email| !email.is_empty())
}

fn matching_login(account: &Value, login: &Value) -> bool {
    login_email(account)
        .is_some_and(|email| login_email(login).is_some_and(|v| v.eq_ignore_ascii_case(email)))
        || same_refresh_token(account, login)
}

fn same_refresh_token(account: &Value, login: &Value) -> bool {
    account["creds"]["refresh_token"].as_str().filter(|token| !token.is_empty())
        .is_some_and(|token| login["refresh_token"].as_str() == Some(token))
}

fn current_account_id<'a>(store: &'a Value, logins: &[Option<Value>]) -> Option<&'a str> {
    let accounts = store["accounts"].as_array()?;
    for login in logins.iter().flatten() {
        if let Some(index) = matching_quota_account(store, login) {
            return accounts[index]["id"].as_str();
        }
        if login_email(login).is_some() {
            // 已知当前登录的身份，但该账号还未保存到账号库。
            return None;
        }
    }
    let id = store["current_id"].as_str()?;
    find_idx(store, id).map(|_| id)
}

// ============================ 官方 CLI 额度自动刷新 ========================

const CLI_QUOTA_REFRESH_MIN: &str = "cli_quota_refresh_min";
const INACTIVE_QUOTA_REFRESH_HOURS: &str = "quota_inactive_refresh_hours";
const INACTIVE_QUOTA_LAST_ATTEMPT: &str = "quota_inactive_last_attempt_ms";

fn cli_quota_refresh_minutes(prefs: &Value) -> u64 {
    prefs[CLI_QUOTA_REFRESH_MIN].as_u64()
        .or_else(|| prefs["quota_refresh_min"].as_u64())
        .filter(|minutes| *minutes <= 60)
        .unwrap_or(5)
}

fn inactive_quota_refresh_hours(prefs: &Value) -> u64 {
    prefs[INACTIVE_QUOTA_REFRESH_HOURS].as_u64()
        .filter(|hours| [0, 6, 12, 24].contains(hours)).unwrap_or(0)
}

fn inactive_quota_due(prefs: &Value, now: i64) -> bool {
    let hours = inactive_quota_refresh_hours(prefs);
    hours > 0 && prefs[INACTIVE_QUOTA_LAST_ATTEMPT].as_i64().is_none_or(|previous|
        now.saturating_sub(previous) >= (hours * 3_600_000) as i64)
}

fn auto_cli_quota_thread() {
    let mut last_active: Option<Instant> = None;
    loop {
        let prefs = load_prefs();
        let minutes = cli_quota_refresh_minutes(&prefs);
        let active_due = minutes > 0 && last_active.is_none_or(|last|
            last.elapsed() >= Duration::from_secs(minutes * 60));
        let inactive_due = inactive_quota_due(&prefs, now_ms());
        if active_due || inactive_due {
            if let Ok(_batch) = BATCH_LOCK.try_lock() {
                if let Ok((active, candidates, _)) = quota_refresh_targets() {
                    if active_due {
                        last_active = Some(Instant::now());
                        if let Some(id) = active.as_deref() {
                            let _ = refresh_account_quota(id, PlanCheck::Automatic, Instant::now());
                        }
                    }
                    let mut inactive = candidates.iter().filter(|id| Some(id.as_str()) != active.as_deref()).peekable();
                    if inactive_due && inactive.peek().is_some()
                        && save_prefs_key_result(INACTIVE_QUOTA_LAST_ATTEMPT, json!(now_ms())).is_ok()
                    {
                        for id in inactive {
                            let _ = refresh_account_quota(id, PlanCheck::Automatic, Instant::now());
                        }
                    }
                }
            }
        }
        if minutes == 0 { last_active = None; }
        std::thread::sleep(Duration::from_secs(20));
    }
}

// ============================ HTTP 路由 ====================================

const INDEX_HTML: &str = include_str!("../../web/index.html");

fn json_resp(code: u16, v: &Value) -> (u16, String) {
    (code, serde_json::to_string(v).unwrap_or_default())
}

fn err_resp(code: u16, msg: &str) -> (u16, String) {
    json_resp(code, &json!({"error": msg}))
}

fn quota_busy_response() -> (u16, String) {
    json_resp(409, &json!({"error": "正在查询额度，请稍后重试", "code": "quota_busy"}))
}

fn archived_account_response(store: &Value, id: &str) -> (u16, String) {
    let Some(i) = find_idx(store, id) else { return err_resp(404, "账号不存在") };
    let current_id = store["current_id"].as_str().unwrap_or("");
    json_resp(200, &account_view(&store["accounts"][i], current_id))
}

fn matching_quota_account(store: &Value, login: &Value) -> Option<usize> {
    let accounts = store["accounts"].as_array()?;
    let mut matches = accounts.iter().enumerate().filter(|(_, account)| matching_login(account, login));
    let (index, account) = matches.next()?;
    let id = account["id"].as_str().filter(|id| !id.is_empty())?;
    let conflicting_email = login_email(account).zip(login_email(login))
        .is_some_and(|(saved, active)| !saved.eq_ignore_ascii_case(active));
    let duplicate_id = accounts.iter().enumerate().any(|(i, row)| i != index && row["id"].as_str() == Some(id));
    (matches.next().is_none() && !conflicting_email && !duplicate_id).then_some(index)
}

fn shared_login_account(store: &Value) -> Option<(usize, u64)> {
    // Desktop and official CLI share the native sign-in. Resolve the card
    // locally without a legacy-file fallback or a token-based API request.
    let entry = preferred_login(keyring_read_entry).ok()??;
    let login = ide_creds_from_blob(&entry.blob)?;
    Some((matching_quota_account(store, &login)?, entry.revision))
}

type QuotaResult<T> = Result<T, (u16, String)>;

fn account_profile_matches(account: &Value, profile: uuid::Uuid) -> bool {
    login_email(account).zip(official_quota::profile_email(&quota_profile_path(profile)).as_deref())
        .is_some_and(|(account_email, profile_email)| account_email.eq_ignore_ascii_case(profile_email))
}

fn quota_refresh_targets() -> QuotaResult<(Option<String>, Vec<String>, usize)> {
    if STARTUP_CHECK_DIR.get().is_some() {
        return Err((409, "启动检查期间不查询额度".into()));
    }
    let _guard = lock_store();
    let store = checked_store().map_err(|error| (500, error))?;
    let active_idx = shared_login_account(&store).map(|(idx, _)| idx);
    let accounts = store["accounts"].as_array().unwrap();
    let active = active_idx.and_then(|idx| accounts[idx]["id"].as_str().map(str::to_owned));
    let candidates: Vec<String> = accounts.iter().enumerate()
        .filter(|(idx, account)| Some(*idx) == active_idx || quota_profile_id(account).is_some())
        .filter_map(|(_, account)| account["id"].as_str()).map(str::to_owned).collect();
    let skipped = accounts.len().saturating_sub(candidates.len());
    Ok((active, candidates, skipped))
}

#[derive(Clone, Copy, PartialEq)]
enum PlanCheck { Automatic, Manual, Force }

// A normal click shortly after a switch, add, auto check or batch shouldn't
// cold-start the same CLI again. Force only joins an overlapping query.
fn reuse_query(completed: Instant, started: Instant, mode: PlanCheck) -> bool {
    completed >= started || (mode != PlanCheck::Force
        && started.duration_since(completed) < Duration::from_secs(30))
}

fn recent_account_view(store: &Value, idx: usize) -> Option<Value> {
    let account = &store["accounts"][idx];
    let quota = &account["quota"];
    if !quota_finished_after(quota, &Value::Null) { return None; }
    let fetched = chrono::DateTime::parse_from_rfc3339(quota["fetched_at"].as_str()?).ok()?;
    let now = now_ms();
    if quota["groups"].as_array()?.iter().flat_map(|g| g["buckets"].as_array().into_iter().flatten())
        .filter_map(|b| chrono::DateTime::parse_from_rfc3339(b["reset"].as_str()?).ok())
        .any(|reset| reset > fetched && reset.timestamp_millis() <= now)
    {
        return None;
    }
    let mut view = account_view(account, store["current_id"].as_str().unwrap_or(""));
    view["reused"] = json!(true);
    Some(view)
}

fn refresh_account_quota(id: &str, plan: PlanCheck, started: Instant) -> QuotaResult<Value> {
    if STARTUP_CHECK_DIR.get().is_some() {
        return Err((409, "启动检查期间不查询额度".into()));
    }
    let profile = {
        let _guard = lock_store();
        let store = checked_store().map_err(|error| (500, error))?;
        let idx = find_idx(&store, id).ok_or((404, "账号不存在".into()))?;
        quota_profile_id(&store["accounts"][idx])
    };
    let account = if let Some(profile) = profile {
        let activity = profile_activity(profile);
        let mut state = activity.lock().unwrap_or_else(|e| e.into_inner());
        // A switch, automatic refresh or another card request may already have
        // completed this exact query while we were waiting.
        let cached = if state.verified.as_ref().is_some_and(|check|
            reuse_query(check.time, started, plan) && check.matches(id, profile))
        {
            let _guard = lock_store();
            let store = checked_store().map_err(|error| (500, error))?;
            let idx = verified_profile_index(&store, id, profile)?;
            recent_account_view(&store, idx)
        } else { None };
        match cached {
            Some(view) => view,
            None => refresh_profile_quota(id, profile, &mut state)?,
        }
    } else {
        refresh_shared_quota(id, plan, started)?
    };
    queue_plan_refresh(&account, plan);
    Ok(account)
}

fn plan_refresh_due(quota: &Value, mode: PlanCheck, now: i64) -> bool {
    if quota["error"].as_str().is_some_and(|message| !message.is_empty()) {
        return false;
    }
    let Some(last) = quota["tier_checked_at_ms"].as_i64() else { return true };
    let has_tier = quota["tier"].as_str().is_some_and(|s| !s.is_empty());
    let hours = if has_tier { 24 } else { 1 };
    mode == PlanCheck::Force || last > now || now.saturating_sub(last) >= hours * 3_600_000
}

fn queue_plan_refresh(account: &Value, mode: PlanCheck) {
    use std::sync::mpsc;
    static QUEUE: OnceLock<mpsc::Sender<(String, i64)>> = OnceLock::new();
    let quota = &account["quota"];
    if !plan_refresh_due(quota, mode, now_ms()) { return; }
    let (Some(id), Some(checked)) = (account["id"].as_str(), quota["checked_at_ms"].as_i64()) else { return };
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, i64)>();
        std::thread::spawn(move || {
            for (id, checked) in rx {
                while let Some(PlanResult::Preempted) = refresh_plan(&id, checked) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        });
        tx
    });
    let _ = queue.send((id.to_owned(), checked));
}

enum PlanResult { Updated, Preempted }

fn refresh_plan(id: &str, requested: i64) -> Option<PlanResult> {
    let (profile, email) = {
        let _guard = lock_store();
        let store = checked_store().ok()?;
        let account = &store["accounts"][find_idx(&store, id)?];
        (quota_profile_id(account), login_email(account)?.to_owned())
    };
    // Release the login promptly if a switch needs this same profile or
    // the shared desktop login. Resume the check after the switch.
    let yield_to_switch = || SWITCH_TARGET.lock().unwrap_or_else(|e| e.into_inner())
        .as_deref().is_some_and(|target| profile.is_none() || target == id);
    if yield_to_switch() { return Some(PlanResult::Preempted); }
    let activity = profile.map(profile_activity);
    let _profile = activity.as_ref().map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
    let checked = {
        let _guard = lock_store();
        let store = checked_store().ok()?;
        let quota = &store["accounts"][find_idx(&store, id)?]["quota"];
        if quota["tier_checked_at_ms"].as_i64().is_some_and(|last| last >= requested)
            || !plan_refresh_due(quota, PlanCheck::Force, now_ms()) { return None; }
        quota["checked_at_ms"].as_i64()?
    };
    let _login = if profile.is_none() {
        Some(CLI_LOGIN_LOCK.lock().unwrap_or_else(|e| e.into_inner()))
    } else { None };
    let matches = |store: &Value| -> Option<usize> {
        let idx = find_idx(store, id)?;
        let account = &store["accounts"][idx];
        if account["quota"]["checked_at_ms"] != checked || quota_profile_id(account) != profile
            || login_email(account)? != email { return None; }
        let valid = match profile {
            Some(profile) => account_profile_matches(account, profile),
            None => shared_login_account(store)?.0 == idx,
        };
        valid.then_some(idx)
    };
    {
        let _guard = lock_store();
        matches(&checked_store().ok()?)?;
    }
    let directory = profile.map(quota_profile_path).unwrap_or_else(home);
    let mut interrupted = false;
    let tier = official_quota::query_plan(&directory, profile.is_some(), &email, || {
        interrupted = yield_to_switch();
        interrupted
    });
    if interrupted { return Some(PlanResult::Preempted); }
    let _guard = lock_store();
    let mut store = checked_store().ok()?;
    let idx = matches(&store)?;
    let quota = &mut store["accounts"][idx]["quota"];
    let now = now_ms();
    quota["reported_tier"] = json!(tier);
    quota["tier_checked_at_ms"] = json!(now);
    quota["checked_at_ms"] = json!(now);
    save_store(&store).ok()?;
    publish_quota(&store, idx);
    Some(PlanResult::Updated)
}

fn verified_profile_index(store: &Value, id: &str, profile: uuid::Uuid) -> QuotaResult<usize> {
    let mut accounts = store["accounts"].as_array().unwrap().iter().enumerate()
        .filter(|(_, account)| quota_profile_id(account) == Some(profile));
    let (idx, account) = accounts.next().ok_or((409, "账号授权已改变，请重试".into()))?;
    if accounts.next().is_some() || account["id"].as_str() != Some(id)
        || !account_profile_matches(account, profile)
    {
        return Err((409, "独立登录与此账号不匹配，请从账号菜单重新授权额度查询".into()));
    }
    Ok(idx)
}

fn refresh_profile_quota(id: &str, profile: uuid::Uuid, activity: &mut ProfileActivity) -> QuotaResult<Value> {
    activity.verified = None;
    {
        let _guard = lock_store();
        let store = checked_store().map_err(|error| (500, error))?;
        verified_profile_index(&store, id, profile)?;
    }
    let usage = official_quota::query_profile(&quota_profile_path(profile)).map_err(|error| (502, error))?;
    let _guard = lock_store();
    let mut store = checked_store().map_err(|error| (500, error))?;
    let idx = verified_profile_index(&store, id, profile)?;
    let view = save_account_quota(&mut store, idx, usage)?;
    record_login_check(activity, profile, &view);
    Ok(view)
}

fn refresh_batch(ids: &[String]) -> Vec<QuotaResult<Value>> {
    let started = Instant::now();
    let pending = Mutex::new(ids.iter());
    let results = Mutex::new(Vec::with_capacity(ids.len()));
    std::thread::scope(|scope| {
        for _ in 0..ids.len().min(3) {
            scope.spawn(|| loop {
                let Some(id) = pending.lock().unwrap().next() else { break };
                let result = refresh_account_quota(id, PlanCheck::Manual, started);
                results.lock().unwrap().push(result);
            });
        }
    });
    results.into_inner().unwrap()
}

fn refresh_shared_quota(id: &str, mode: PlanCheck, started: Instant) -> QuotaResult<Value> {
    static LAST: Mutex<Option<(String, u64, Instant)>> = Mutex::new(None);
    if std::env::var("AGY_ADC_AUTH").is_ok_and(|value| value.eq_ignore_ascii_case("true")) {
        return Err((409, "官方 CLI 使用 Google Cloud 登录配置，无法匹配账号库中的登录".into()));
    }
    let _login = CLI_LOGIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let login_revision = {
        let _guard = lock_store();
        let store = checked_store().map_err(|error| (500, error))?;
        if find_idx(&store, id).is_none() {
            return Err((404, "账号不存在".into()));
        }
        let (idx, revision) = shared_login_account(&store)
            .ok_or((409, "请从账号更多菜单授权额度查询".into()))?;
        if store["accounts"][idx]["id"].as_str() != Some(id) || quota_profile_id(&store["accounts"][idx]).is_some() {
            return Err((409, "请从账号更多菜单授权额度查询".into()));
        }
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref().is_some_and(|(account, rev, time)|
            account == id && *rev == revision && reuse_query(*time, started, mode))
        {
            if let Some(view) = recent_account_view(&store, idx) { return Ok(view); }
        }
        *last = None;
        revision
    };
    let usage = official_quota::query(&home()).map_err(|error| (502, error))?;

    let _guard = lock_store();
    let mut store = checked_store().map_err(|error| (500, error))?;
    let (idx, _) = shared_login_account(&store)
        .filter(|(idx, revision)| *revision == login_revision
            && store["accounts"][*idx]["id"].as_str() == Some(id)
            && quota_profile_id(&store["accounts"][*idx]).is_none())
        .ok_or((409, "查询期间登录信息已更新，请重试".into()))?;
    let view = save_account_quota(&mut store, idx, usage)?;
    if view["quota"]["error"] == "" {
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.to_owned(), login_revision, Instant::now()));
    }
    Ok(view)
}

fn quota_snapshot(previous: &Value, usage: Usage, checked: i64) -> (Value, Option<String>) {
    let mut quota = json!({
        "checked_at_ms": checked, "source": "official_cli",
        "reported_tier": previous["reported_tier"], "tier_checked_at_ms": previous["tier_checked_at_ms"],
    });
    let (groups, tier) = match usage {
        Usage::Report { groups, tier } => (groups, tier),
        Usage::Summary { kind, tier, notices } => {
            quota["summary_kind"] = json!(kind);
            quota["notices"] = json!(notices);
            (Vec::new(), tier)
        }
        Usage::RetryRequired(error) => {
            quota["fetched_at"] = previous["fetched_at"].clone();
            quota["groups"] = previous.get("groups").cloned().unwrap_or(json!([]));
            quota["error"] = json!(error);
            quota["error_code"] = json!("QUOTA_RETRY_REQUIRED");
            return (quota, None);
        }
        Usage::VerificationRequired(challenge) => {
            quota["fetched_at"] = previous["fetched_at"].clone();
            quota["groups"] = previous.get("groups").cloned().unwrap_or(json!([]));
            quota["error"] = json!("Google 要求验证此账号");
            quota["error_code"] = json!("VALIDATION_REQUIRED");
            quota["http_status"] = json!(403);
            return (quota, challenge.url);
        }
    };
    // Switching report formats can mean the subscription has changed.
    if quota["summary_kind"] != previous["summary_kind"] {
        quota["reported_tier"] = Value::Null;
        quota["tier_checked_at_ms"] = Value::Null;
    }
    if let Some(tier) = tier {
        quota["reported_tier"] = json!(tier);
        quota["tier_checked_at_ms"] = json!(checked);
    }
    quota["fetched_at"] = json!(now_iso());
    quota["groups"] = json!(groups);
    (quota, None)
}

fn save_account_quota(store: &mut Value, idx: usize, usage: Usage) -> QuotaResult<Value> {
    let checked = now_ms();
    let id = store["accounts"][idx]["id"].as_str().ok_or((500, "缺少账号 ID".into()))?.to_owned();
    let (quota, link) = quota_snapshot(&store["accounts"][idx]["quota"], usage, checked);
    store["accounts"][idx]["quota"] = quota;
    save_store(store).map_err(|error| (500, error))?;
    if let Some(url) = link {
        verification_links().insert(id, (checked, url));
    } else {
        verification_links().remove(&id);
    }
    Ok(publish_quota(store, idx))
}

fn publish_quota(store: &Value, idx: usize) -> Value {
    let current = store["current_id"].as_str().unwrap_or("");
    let view = account_view(&store["accounts"][idx], current);
    if let Some(app) = APP_HANDLE.get() {
        let _ = app.emit_to("main", "agy-quota-updated", json!({
            "id": view["id"],
            "quota": view["quota"],
        }));
    }
    view
}

fn quota_finished_after(quota: &Value, last_seen: &Value) -> bool {
    if quota["source"] != "official_cli" || quota["error"].as_str().is_some_and(|error| !error.is_empty()) {
        return false;
    }
    let Some(fetched) = quota["fetched_at"].as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok()) else { return false };
    if last_seen.is_null() { return true; }
    last_seen.as_str().and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .is_some_and(|previous| fetched > previous)
}

enum QuotaAuthorization {
    Pending(Arc<AtomicBool>),
    Authorized(String),
    Failed(String),
}

fn quota_authorizations() -> &'static Mutex<HashMap<String, QuotaAuthorization>> {
    static AUTHORIZATIONS: OnceLock<Mutex<HashMap<String, QuotaAuthorization>>> = OnceLock::new();
    AUTHORIZATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

// Called with the store locked. A new login may target an existing card, but
// conflicting emails or credentials must never merge two archives.
fn official_login_index(store: &mut Value, creds: Value) -> Result<usize, String> {
    let email = login_email(&creds).ok_or("无法确认官方登录邮箱")?;
    if !email.contains('@') || email.chars().any(char::is_whitespace) {
        return Err("官方登录邮箱无效".into());
    }
    let accounts = store["accounts"].as_array().ok_or("账号库无效")?;
    if accounts.iter().any(|a| matching_login(a, &creds))
        && matching_quota_account(store, &creds).is_none()
    {
        return Err("账号库已有冲突的身份记录，已停止添加".into());
    }
    let id = reconcile_snapshot_account(store, creds, None).ok_or("无法核对账号身份")?;
    find_idx(store, id.as_str().ok_or("账号 ID 无效")?).ok_or_else(|| "无法添加账号".into())
}

fn bind_quota_profile(target: Option<&str>, email: &str, profile: uuid::Uuid, usage: Usage,
                      activity: &mut ProfileActivity) -> Result<(String, Option<uuid::Uuid>), String> {
    let _guard = lock_store();
    let mut store = checked_store()?;
    let idx = if let Some(id) = target {
        find_idx(&store, id).ok_or("授权对应的账号存档已经删除")?
    } else {
        let raw = official_quota::login_for_switch(&quota_profile_path(profile), email)?;
        let creds = ide_creds_from_blob(&raw).ok_or("官方登录身份不一致，请重新登录")?;
        official_login_index(&mut store, creds)?
    };
    let account = &mut store["accounts"][idx];
    if !login_email(account).is_some_and(|e| e.eq_ignore_ascii_case(email))
        || !account_profile_matches(account, profile) {
        return Err("授权登录与此存档邮箱不一致或无法确认，请重新授权并选择对应账号".into());
    }
    let id = account["id"].as_str().ok_or("账号 ID 无效")?.to_owned();
    let previous = quota_profile_id(account);
    if let Usage::RetryRequired(error) = &usage {
        // A failed replacement must not displace a previously working login.
        if previous.is_some() { return Err(format!("{error}，已保留原有授权")); }
        if target.is_some() {
            let raw = official_quota::login_for_switch(&quota_profile_path(profile), email)?;
            ide_creds_from_blob(&raw).ok_or("官方登录身份不一致，请重新登录")?;
        }
    }
    // Refresh must use the same verified login that received the challenge,
    // including when the user just replaced an expired login.
    account["quota_profile"] = json!(profile.simple().to_string());
    let view = save_account_quota(&mut store, idx, usage).map_err(|(_, error)| error)?;
    record_login_check(activity, profile, &view);
    queue_plan_refresh(&view, PlanCheck::Manual);
    let _ = std::fs::remove_file(quota_profile_path(profile).join(PENDING_QUOTA_PROFILE));
    // An old profile is removable only once no archive references it.
    Ok((id, previous.filter(|old| !store["accounts"].as_array().unwrap().iter()
        .any(|account| quota_profile_id(account) == Some(*old)))))
}

fn authorize_quota_account(target: Option<&str>) -> QuotaResult<Value> {
    if STARTUP_CHECK_DIR.get().is_some() {
        return Err((409, "启动检查期间不打开授权窗口".into()));
    }
    let store = checked_store().map_err(|error| (500, error))?;
    let account_email = if let Some(id) = target {
        let idx = find_idx(&store, id).ok_or((404, "账号不存在".into()))?;
        Some(login_email(&store["accounts"][idx]).map(str::to_owned)
            .ok_or((409, "账号存档缺少邮箱，暂时无法核对授权身份".into()))?)
    } else { None };
    let request_id = target.map(str::to_owned).unwrap_or_else(|| format!("add-{}", uuid::Uuid::new_v4()));
    let id = request_id.as_str();

    let mut authorizations = quota_authorizations().lock().unwrap_or_else(|e| e.into_inner());
    if matches!(authorizations.get(id), Some(QuotaAuthorization::Pending(_))) {
        return Ok(json!({"status": "pending"}));
    }
    if authorizations.values().any(|status| matches!(status, QuotaAuthorization::Pending(_))) {
        return Err((409, "请先完成正在进行的账号授权".into()));
    }
    if target.is_none() {
        authorizations.retain(|key, _| !key.starts_with("add-"));
    }
    let profile = uuid::Uuid::new_v4();
    let profile_path = quota_profile_path(profile);
    std::fs::create_dir_all(quota_profiles_dir()).and_then(|()| std::fs::create_dir(&profile_path))
        .map_err(|_| (500, "无法为账号创建独立登录目录".into()))?;
    if std::fs::write(profile_path.join(PENDING_QUOTA_PROFILE), []).is_err() {
        remove_quota_profile(profile);
        return Err((500, "无法初始化独立登录目录".into()));
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    authorizations.insert(id.to_owned(), QuotaAuthorization::Pending(cancelled.clone()));
    let account_id = id.to_owned();
    if std::thread::Builder::new().name("quota-authorization".into()).spawn(move || {
        let status = match official_quota::authorize_profile(&profile_path, &cancelled).and_then(|()| {
            let activity = profile_activity(profile);
            let mut state = activity.lock().unwrap_or_else(|e| e.into_inner());
            if cancelled.load(Ordering::Relaxed) {
                return Err("账号授权已取消".into());
            }
            let email = official_quota::profile_email(&profile_path).ok_or("无法核对官方登录邮箱")?;
            if account_email.as_ref().is_some_and(|expected| !email.eq_ignore_ascii_case(expected)) {
                return Err("授权登录与此存档邮箱不一致或无法确认，请重新授权并选择对应账号".into());
            }
            let usage = official_quota::query_profile(&profile_path).unwrap_or_else(Usage::RetryRequired);
            bind_quota_profile(account_email.as_ref().map(|_| account_id.as_str()), &email, profile, usage, &mut state)
        })
        {
            Ok((bound_id, previous)) => {
                if let Some(old) = previous {
                    retire_quota_profile(old);
                }
                if account_email.is_none() { refresh_tray(); }
                QuotaAuthorization::Authorized(bound_id)
            }
            Err(error) => {
                remove_quota_profile(profile);
                QuotaAuthorization::Failed(error)
            }
        };
        quota_authorizations().lock().unwrap_or_else(|e| e.into_inner()).insert(account_id, status);
    }).is_err() {
        authorizations.remove(id);
        remove_quota_profile(profile);
        return Err((500, "无法启动账号授权，请重试".into()));
    }
    Ok(json!({"status": "pending", "request_id": id}))
}

fn quota_authorization_status(id: &str) -> QuotaResult<Value> {
    let authorizations = quota_authorizations().lock().unwrap_or_else(|e| e.into_inner());
    match authorizations.get(id) {
        Some(QuotaAuthorization::Pending(_)) => Ok(json!({"status": "pending"})),
        Some(QuotaAuthorization::Failed(error)) => Err((409, error.clone())),
        Some(QuotaAuthorization::Authorized(bound_id)) => {
            let store = checked_store().map_err(|error| (500, error))?;
            let idx = find_idx(&store, bound_id).ok_or((404, "账号不存在".into()))?;
            let current = store["current_id"].as_str().unwrap_or("");
            let account = account_view(&store["accounts"][idx], current);
            let status = if account["quota"]["error_code"] == "VALIDATION_REQUIRED" {
                "verification_required"
            } else {
                "authorized"
            };
            Ok(json!({"status": status, "account": account}))
        }
        None => Err((404, "未找到正在进行的账号授权".into())),
    }
}

fn route(method: &Method, path: &str, body: &Value) -> (u16, String) {
    match (method, path) {
        // ---------- 页面 ----------
        (Method::Get, "/" | "/index.html") => (200, INDEX_HTML.to_string()),
        // 与账号状态分离的本地实例标识，避免把其他服务或过期记录当作当前实例。
        (Method::Get, "/api/instance") => json_resp(200, &json!({
            "app": "agy-switch",
            "instance_id": INSTANCE_INFO.get().map(|info| info.instance_id.as_str()),
        })),
        // ---------- 唤醒 ----------
        (Method::Post | Method::Get, "/api/show") => {
            if let Some(app) = APP_HANDLE.get() {
                show_main_window(app);
            }
            json_resp(200, &json!({"ok": true}))
        },
        // ---------- 查询 ----------
        (Method::Get, "/api/state") => {
            let state = state_view();
            json_resp(if state.get("error").is_some() { 500 } else { 200 }, &state)
        }
        (Method::Post, "/api/accounts/order") => {
            let Some(ids) = body.get("ids").and_then(Value::as_array) else {
                return err_resp(400, "ids must be an array of strings");
            };
            if ids.iter().any(|v| !v.is_string()) {
                return err_resp(400, "ids must be an array of strings");
            }
            let store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            match save_account_order(&store, &json!(ids)) {
                Ok(order) => {
                    refresh_tray();
                    json_resp(200, &json!({"account_order": order}))
                }
                Err(e) => err_resp(500, &e),
            }
        },
        (Method::Get, "/api/quota") => err_resp(405, "请通过账号卡片的刷新按钮查询额度"),
        // ---------- 账号操作 ----------
        (Method::Post, "/api/add") => {
            let guard = lock_store();
            let mut store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            // 优先收编 IDE 正在使用的账号（keyring 正源），无则退回 CLI 文件层
            let creds = match ide_current_creds() {
                Ok(native) => native.or_else(read_live_creds),
                Err(error) => return err_resp(409, &error),
            };
            let Some(creds) = creds else {
                return err_resp(400, "未找到当前登录凭据（IDE 未登录且无 CLI 凭据文件）");
            };
            if creds.get("email").and_then(Value::as_str).unwrap_or("").trim().is_empty() {
                return err_resp(400, "暂时无法识别当前账号邮箱，请在 Antigravity 中完成登录后重试");
            }
            let label = body.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let Some(id) = reconcile_snapshot_account(&mut store, creds, Some(label)) else {
                return err_resp(400, "当前登录快照的账号信息不一致或缺少续期凭据，请重新登录后重试");
            };
            store["current_id"] = id.clone();
            if let Err(error) = save_store(&store) {
                return err_resp(500, &error);
            }
            drop(guard);
            refresh_tray();
            archived_account_response(&store, id.as_str().unwrap_or(""))
        }
        (Method::Post, "/api/import") => {
            let creds = match body.get("creds") {
                Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                    Ok(v) => v,
                    Err(_) => return err_resp(400, "凭据不是合法 JSON"),
                },
                Some(v @ Value::Object(_)) => v.clone(),
                _ => return err_resp(400, "凭据需包含 refresh_token"),
            };
            if creds.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                return err_resp(400, "凭据需包含 refresh_token");
            }
            let mut creds = creds;
            if creds.get("email").and_then(|e| e.as_str()).unwrap_or("").is_empty() {
                if let Some(at) = creds.get("access_token").and_then(|v| v.as_str()) {
                    if let Some(em) = fetch_email(at) {
                        creds["email"] = json!(em);
                    }
                }
            }
            let label = body.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let guard = lock_store();
            let mut store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            let acc = upsert_account(&mut store, creds, Some(label));
            if let Err(error) = save_store(&store) {
                return err_resp(500, &error);
            }
            drop(guard);
            refresh_tray();
            archived_account_response(&store, acc["id"].as_str().unwrap_or(""))
        }
        (Method::Post, "/api/switch") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            match do_switch_by_id(id) {
                Ok(prev) => json_resp(
                    200,
                    &json!({"ok": true, "prev_email": prev, "restart_needed": ide_running()}),
                ),
                Err(e) => err_resp(500, &e),
            }
        }
        (Method::Post, "/api/delete") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let guard = lock_store();
            let mut store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            let Some(idx) = find_idx(&store, id) else {
                return err_resp(404, "账号不存在");
            };
            let removed = store["accounts"].as_array_mut().unwrap().remove(idx);
            if store["current_id"].as_str() == Some(id) {
                store["current_id"] = Value::Null;
            }
            if let Err(error) = save_store(&store) { return err_resp(500, &error); }
            verification_links().remove(id);
            drop(guard);
            if let Some(QuotaAuthorization::Pending(cancelled)) = quota_authorizations()
                .lock().unwrap_or_else(|e| e.into_inner()).get(id)
            {
                cancelled.store(true, Ordering::Relaxed);
            }
            if let Some(profile) = quota_profile_id(&removed).filter(|profile|
                !store["accounts"].as_array().unwrap().iter().any(|a| quota_profile_id(a) == Some(*profile)))
            {
                retire_quota_profile(profile);
            }
            refresh_tray();
            json_resp(200, &json!({"ok": true}))
        }
        (Method::Post, "/api/export") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            let store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            let Some(idx) = find_idx(&store, id) else {
                return err_resp(404, "账号不存在");
            };
            let creds = clean_creds(&store["accounts"][idx]["creds"]);
            let content = match serde_json::to_string_pretty(&creds) {
                Ok(c) => c,
                Err(e) => return err_resp(500, &e.to_string()),
            };
            if path.is_empty() {
                // 无路径（网页版）：返回内容由前端触发下载
                return json_resp(200, &json!({"ok": true, "content": content}));
            }
            if !path.to_lowercase().ends_with(".json") {
                return err_resp(400, "导出路径需以 .json 结尾");
            }
            if let Err(e) = std::fs::write(path, &content) {
                return err_resp(500, &format!("写入失败: {e}"));
            }
            json_resp(200, &json!({"ok": true, "path": path}))
        }
        (Method::Get, "/api/prefs") => {
            let mut prefs = load_prefs();
            let minutes = cli_quota_refresh_minutes(&prefs);
            let hours = inactive_quota_refresh_hours(&prefs);
            if !prefs.is_object() { prefs = json!({}); }
            prefs[CLI_QUOTA_REFRESH_MIN] = json!(minutes);
            prefs[INACTIVE_QUOTA_REFRESH_HOURS] = json!(hours);
            json_resp(200, &prefs)
        }
        (Method::Post, "/api/prefs") => {
            if let Some(value) = body.get(INACTIVE_QUOTA_REFRESH_HOURS) {
                if !value.as_u64().is_some_and(|hours| [0, 6, 12, 24].contains(&hours)) {
                    return err_resp(400, "请选择关闭或每 6、12、24 小时刷新一次");
                }
                if let Err(error) = save_prefs_key_result(INACTIVE_QUOTA_REFRESH_HOURS, value.clone()) {
                    return err_resp(500, &error);
                }
            }
            if let Some(value) = body.get(CLI_QUOTA_REFRESH_MIN) {
                if !value.as_u64().is_some_and(|minutes| minutes <= 60) {
                    return err_resp(400, "CLI quota refresh interval must be between 0 and 60 minutes");
                }
                if let Err(error) = save_prefs_key_result(CLI_QUOTA_REFRESH_MIN, value.clone()) {
                    return err_resp(500, &error);
                }
            }
            if let Some(t) = body.get("theme").and_then(|v| v.as_str()) {
                if t == "light" || t == "dark" {
                    save_prefs_key("theme", json!(t));
                }
            }
            if let Some(v) = body.get("close_to_tray").and_then(|v| v.as_bool()) {
                save_prefs_key("close_to_tray", json!(v));
            }
            if let Some(l) = body.get("lang").and_then(|v| v.as_str()) {
                if l == "zh" || l == "en" {
                    save_prefs_key("lang", json!(l));
                }
            }
            if let Some(p) = body.get("ide_path").and_then(|v| v.as_str()) {
                save_prefs_key("ide_path", json!(p.trim()));
            }
            json_resp(200, &json!({"ok": true}))
        }
        (Method::Post, "/api/rename") => {
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let label = body.get("label").and_then(|v| v.as_str()).unwrap_or("").trim();
            let guard = lock_store();
            let mut store = match checked_store() { Ok(store) => store, Err(error) => return err_resp(500, &error) };
            let Some(idx) = find_idx(&store, id) else {
                return err_resp(404, "账号不存在");
            };
            if !label.is_empty() {
                store["accounts"][idx]["label"] = json!(label);
                store["accounts"][idx]["custom_label"] = json!(true);
                if let Err(error) = save_store(&store) { return err_resp(500, &error); }
                drop(guard);
                refresh_tray();
            }
            let cur = store["current_id"].as_str().unwrap_or("");
            json_resp(200, &account_view(&store["accounts"][idx], cur))
        }
        (Method::Post, "/api/quota") => {
            let Some(id) = body["id"].as_str().filter(|id| !id.is_empty()) else {
                return err_resp(400, "缺少账号 ID");
            };
            let started = Instant::now();
            let plan = if body["force_plan"] == true { PlanCheck::Force } else { PlanCheck::Manual };
            match refresh_account_quota(id, plan, started) {
                Ok(account) => json_resp(200, &account),
                Err((status, error)) => err_resp(status, &error),
            }
        }
        (Method::Post, "/api/quota/authorize" | "/api/quota/auth_status") => {
            let id = body["id"].as_str().filter(|id| !id.is_empty());
            let result = match (path, id, body["add"] == true) {
                ("/api/quota/authorize", None, true) if body.get("id").is_none() => authorize_quota_account(None),
                ("/api/quota/authorize", Some(id), false) => authorize_quota_account(Some(id)),
                ("/api/quota/auth_status", Some(id), false) => quota_authorization_status(id),
                _ => return err_resp(400, "请指定唯一的账号或添加操作"),
            };
            match result {
                Ok(status) => json_resp(200, &status),
                Err((status, error)) => err_resp(status, &error),
            }
        }
        (Method::Post, "/api/refresh_all") => {
            let Ok(_batch) = BATCH_LOCK.try_lock() else {
                return quota_busy_response();
            };
            let (active, mut ids, skipped) = match quota_refresh_targets() {
                Ok(targets) => targets,
                Err((status, error)) => return err_resp(status, &error),
            };
            ids.sort_by_key(|id| Some(id.as_str()) != active.as_deref());
            let mut accounts = Vec::new();
            let mut failed = 0;
            let mut updated = 0;
            let mut reused = 0;
            for result in refresh_batch(&ids) {
                match result {
                    Ok(account) => {
                        if account["quota"]["error_code"] == "VALIDATION_REQUIRED" {
                            failed += 1;
                        } else if account["reused"] == true {
                            reused += 1;
                        } else {
                            updated += 1;
                        }
                        accounts.push(account);
                    }
                    Err(_) => failed += 1,
                }
            }
            json_resp(200, &json!({
                "accounts": accounts,
                "quota_refresh": {"updated_count": updated, "reused_count": reused, "skipped_count": skipped, "failed_count": failed},
            }))
        }
        (Method::Post, "/api/oauth_start") => match oauth_start() {
            Ok(url) => json_resp(200, &json!({"ok": true, "auth_url": url})),
            Err(e) => err_resp(500, &e),
        },
        (Method::Post, "/api/start_ide") => {
            let (ok, message) = start_ide();
            json_resp(200, &json!({"ok": ok, "message": message}))
        }
        (Method::Post, "/api/stop_ide") => {
            let (ok, message) = stop_ide();
            json_resp(200, &json!({"ok": ok, "message": message}))
        }
        (Method::Post, "/api/restart_ide") => {
            let (ok, message) = restart_ide();
            json_resp(200, &json!({"ok": ok, "message": message}))
        }
        (Method::Post | Method::Get, "/api/browse_ide") => {
            if let Some(path) = browse_ide_exe() {
                json_resp(200, &json!({"ok": true, "path": path}))
            } else {
                json_resp(200, &json!({"ok": false, "cancelled": true}))
            }
        }
        _ => err_resp(404, "not found"),
    }
}

fn handle_request(mut req: tiny_http::Request) {
    let method = req.method().clone();
    let url = req.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let local = format!("127.0.0.1:{}", INSTANCE_INFO.get().expect("server is initialized").port);
    let origin = format!("http://{local}");
    let headers = req.headers();
    if !headers.iter().any(|h| h.field.equiv("Host") && h.value.as_str() == local)
        || headers.iter().any(|h| h.field.equiv("Origin") && h.value.as_str() != origin)
    {
        let _ = req.respond(Response::from_string("Invalid local origin").with_status_code(403));
        return;
    }
    if method == Method::Post && path != "/api/show" {
        let headers = req.headers();
        let json = headers.iter().any(|header| header.field.equiv("Content-Type")
            && header.value.as_str().split(';').next().is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json")));
        if !json {
            let _ = req.respond(Response::from_string(r#"{"error":"请求需要 JSON 格式"}"#)
                .with_status_code(415).with_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap()));
            return;
        }
    }
    let mut body = Value::Null;
    if method == Method::Post {
        let mut s = String::new();
        let _ = req.as_reader().read_to_string(&mut s);
        body = serde_json::from_str(&s).unwrap_or(Value::Null);
    }
    let (code, payload) = route(&method, &path, &body);
    let ctype = if path.starts_with("/api") {
        "application/json; charset=utf-8"
    } else {
        "text/html; charset=utf-8"
    };
    let resp = Response::from_string(payload)
        .with_status_code(code)
        .with_header(Header::from_bytes(&b"Content-Type"[..], ctype.as_bytes()).unwrap())
        .with_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap());
    let _ = req.respond(resp);
}

// ============================ 启动 ========================================

/// Reconcile a collected snapshot without inventing anonymous accounts or
/// replacing a newer saved login with an expired IDE/keyring snapshot.
fn reconcile_snapshot_account(store: &mut Value, mut creds: Value, label: Option<&str>) -> Option<Value> {
    let rt = creds.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let by_refresh = store_find_by_refresh(store, rt);
    let mut email = creds.get("email").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if let Some(i) = by_refresh {
        let stored_email = store["accounts"][i].get("email").and_then(Value::as_str).unwrap_or("");
        if !email.is_empty() && !stored_email.is_empty() && !stored_email.eq_ignore_ascii_case(&email) {
            return None;
        }
    }
    let by_email = if email.is_empty() { None } else {
        store["accounts"].as_array()?.iter().position(|a| a.get("email").and_then(Value::as_str)
            .map(|stored| stored.eq_ignore_ascii_case(&email)).unwrap_or(false))
    };
    if let Some(i) = by_email.or(by_refresh) {
        let acc = &mut store["accounts"][i];
        let stored_email = acc.get("email").and_then(Value::as_str).unwrap_or("");
        if !stored_email.is_empty() {
            email = stored_email.to_string();
        }
        if !email.is_empty() {
            creds["email"] = json!(email);
            acc["email"] = json!(email);
        }
        let incoming_expiry = creds.get("expiry_date").and_then(Value::as_i64).unwrap_or(0);
        let stored_expiry = acc["creds"].get("expiry_date").and_then(Value::as_i64).unwrap_or(0);
        let stored_access_missing = acc["creds"].get("access_token").and_then(Value::as_str).unwrap_or("").is_empty();
        if stored_access_missing || incoming_expiry >= stored_expiry {
            acc["creds"] = creds;
        }
        if let Some(label) = label.map(str::trim).filter(|s| !s.is_empty()) {
            acc["label"] = json!(label);
            acc["custom_label"] = json!(true);
        }
        return acc.get("id").cloned();
    }
    if email.is_empty() { return None; }
    creds["email"] = json!(email);
    Some(upsert_account(store, creds, label)["id"].clone())
}

fn bootstrap_first_account() {
    let _guard = lock_store();
    let mut store = match checked_store() { Ok(store) => store, Err(error) => { app_log(&error); return; } };
    let empty = store["accounts"].as_array().map(|a| a.is_empty()).unwrap_or(true);
    if empty && load_prefs()["account_order"].as_array().is_some_and(|ids| !ids.is_empty()) {
        app_log("账号库为空且存在历史账号排序，已跳过自动初始化");
        return;
    }
    let mut ide_id: Option<Value> = None;
    let mut dirty = false;
    // Resolve identity before adding; an expired keyring can outlive a new OAuth login.
    let native = match ide_current_creds() {
        Ok(native) => native,
        Err(error) => { app_log(&error); return; }
    };
    if let Some(creds) = native {
        let before = store.clone();
        ide_id = reconcile_snapshot_account(&mut store, creds, None);
        dirty |= store != before;
    }
    let empty_after = store["accounts"].as_array().map(|a| a.is_empty()).unwrap_or(true);
    if empty_after {
        if let Some(creds) = read_live_creds() {
            let before = store.clone();
            let _ = reconcile_snapshot_account(&mut store, creds, None);
            dirty |= store != before;
        }
    }
    // An older switcher may have selected a different account in the legacy slot.
    if empty || (ide_id.is_some() && ide_id.as_ref() != Some(&store["current_id"])) {
        let target = ide_id.or_else(|| {
            store["accounts"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|x| x.get("id").cloned())
        });
        if let Some(id) = target {
            store["current_id"] = id;
        }
        dirty = true;
    }
    if dirty {
        if let Err(error) = save_store(&store) { app_log(&error); }
    }
}

fn is_agy_server(port: u16) -> bool {
    let Ok(client) = local_network::loopback_client() else { return false };
    let has_accounts = client
        .get(format!("http://127.0.0.1:{port}/api/state"))
        .timeout(Duration::from_secs(2))
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok())
        .map(|v| v.get("accounts").is_some())
        .unwrap_or(false);
    has_accounts && client.get(format!("http://127.0.0.1:{port}/"))
        .send().ok().and_then(|r| r.text().ok())
        .is_some_and(|html| html.contains("<title>AGY·SWITCH</title>"))
}

fn main() {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--report-plan") {
        official_quota::report_plan();
        return;
    }
    // 自动核验使用全新数据目录；窗口创建前禁用可见性、焦点和桌面输入。
    let args = std::env::args().collect::<Vec<_>>();
    let startup_check = args.get(1).is_some_and(|arg| arg == "--startup-check");
    if startup_check {
        let Some(dir) = args.get(2).map(PathBuf::from) else {
            eprintln!("--startup-check requires a new, isolated directory");
            std::process::exit(2);
        };
        if let Err(e) = std::fs::create_dir(&dir) {
            eprintln!("Cannot create new startup-check directory: {e}");
            std::process::exit(2);
        }
        let _ = STARTUP_CHECK_DIR.set(dir);
    }
    let _ = std::fs::create_dir_all(store_file().parent().unwrap());
    app_log("=== AGY·SWITCH STARTUP ===");
    let instance_dir = home().join(".agy-switch");
    // 锁由系统随进程释放，不受随机端口、崩溃遗留记录或同时双击影响。
    let _instance_guard = match InstanceGuard::try_acquire(&instance_dir) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            if local_network::wake_existing_instance(&instance_dir, Duration::from_secs(5)) {
                app_log("Existing instance woken at its recorded loopback port; exiting second instance.");
            } else {
                app_log("ERROR: Existing instance owns the startup lock but did not respond within 5 seconds.");
            }
            return;
        }
        Err(e) => {
            app_log(&format!("ERROR: Cannot acquire instance lock: {e}"));
            return;
        }
    };

    // 兼容仍运行在原固定端口、尚未使用实例锁的旧版。
    if !startup_check && is_agy_server(8791) {
        app_log("Instance already running on 8791, calling /api/show to focus window");
        if let Ok(client) = local_network::loopback_client() {
            let _ = client.post("http://127.0.0.1:8791/api/show").send();
        }
        app_log("Wake request sent, exiting second instance.");
        return;
    }

    // 保留已绑定的 listener 交给 HTTP 服务；首选区间被 Windows 保留时使用端口 0。
    let listener = match bind_loopback(8791..=8800) {
        Ok(listener) => listener,
        Err(e) => {
            app_log(&format!("ERROR: Cannot bind loopback service, including a system-assigned port: {e}"));
            return;
        }
    };
    let port = listener.local_addr().expect("bound loopback address").port();
    let info = InstanceInfo { port, instance_id: uuid::Uuid::new_v4().to_string() };
    let _ = INSTANCE_INFO.set(info.clone());
    let server = match Server::from_listener(listener, None) {
        Ok(server) => Arc::new(server),
        Err(e) => {
            app_log(&format!("ERROR: Cannot start loopback HTTP service: {e}"));
            return;
        }
    };
    for _ in 0..4 {
        let server = server.clone();
        std::thread::spawn(move || {
            while let Ok(request) = server.recv() { handle_request(request); }
        });
    }
    if let Err(e) = _instance_guard.publish(&info) {
        app_log(&format!("ERROR: Cannot publish local instance address: {e}"));
        return;
    }
    let server_url = format!("http://127.0.0.1:{port}/");
    app_log(&format!("Server bound to {server_url}"));
    println!("[agy] AGY·SWITCH v{APP_VERSION} — {server_url}");

    if !startup_check {
        bootstrap_first_account();
        recover_pending_quota_profiles();
    }

    if !startup_check {
        std::thread::spawn(auto_cli_quota_thread);
    }

    // 偏好：主题 + 上次窗口尺寸/位置
    let prefs = load_prefs();
    let dark = prefs.get("theme").and_then(|v| v.as_str()) == Some("dark");
    let win_prefs = prefs.get("win").cloned().unwrap_or(json!({}));
    let (w, h) = (
        win_prefs.get("w").and_then(|v| v.as_f64()).unwrap_or(410.0).clamp(360.0, 3840.0),
        win_prefs.get("h").and_then(|v| v.as_f64()).unwrap_or(800.0).clamp(520.0, 2160.0),
    );
    let pos: Option<(f64, f64)> = match (
        win_prefs.get("x").and_then(|v| v.as_f64()),
        win_prefs.get("y").and_then(|v| v.as_f64()),
    ) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .setup(move |app| {
            app_log("Tauri setup hook started");
            let _ = APP_HANDLE.set(app.handle().clone());
            let url = tauri::Url::parse(&server_url).expect("server url");
            let check_url = server_url.clone();
            let mut builder = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url))
                .disable_drag_drop_handler()
                .title("AGY·SWITCH")
                .inner_size(w, h)
                .min_inner_size(360.0, 520.0)
                .visible(!startup_check)
                .focused(!startup_check)
                .focusable(!startup_check)
                .skip_taskbar(startup_check)
                .on_page_load(move |window, payload| {
                    if startup_check
                        && payload.event() == tauri::webview::PageLoadEvent::Finished
                        && payload.url().as_str() == check_url
                    {
                        app_log("STARTUP_CHECK_OK: hidden WebView2 loaded the loopback page");
                        window.app_handle().exit(0);
                    }
                })
                .theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }));
            if startup_check {
                builder = builder.data_directory(home().join("webview"));
            }
            if let Some((x, y)) = pos {
                if x >= 0.0 && y >= 0.0 {
                    builder = builder.position(x, y);
                } else {
                    builder = builder.center();
                }
            } else {
                builder = builder.center();
            }
            app_log("Calling builder.build()...");
            let win = match builder.build() {
                Ok(w) => {
                    app_log("builder.build() succeeded!");
                    w
                }
                Err(e) => {
                    app_log(&format!("ERROR: builder.build() failed: {e}"));
                    return Err(e.into());
                }
            };
            if startup_check {
                app_log("Startup check window is hidden, unfocused and non-focusable; account sync and tray are disabled");
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(15));
                    app_log("ERROR: STARTUP_CHECK_TIMEOUT");
                    handle.exit(2);
                });
                return Ok(());
            }
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
            app_log("Window show/unminimize/set_focus completed");
            // 托盘：构建时直接挂菜单（账号快捷切换子菜单），右键弹出
            let tray_menu = build_tray_menu(app.handle())?;
            let _ = tauri::tray::TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("AGY·SWITCH")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    let id = event.id().as_ref().to_string();
                    match id.as_str() {
                        "show" => show_main_window(app),
                        "quit" => app.exit(0),
                        "start_ide" => { let _ = start_ide(); }
                        "stop_ide" => { let _ = stop_ide(); }
                        "restart_ide" => { let _ = restart_ide(); }
                        _ => {
                            if let Some(acc_id) = id.strip_prefix("acc:") {
                                let acc_id = acc_id.to_owned();
                                std::thread::spawn(move || {
                                    let _ = do_switch_by_id(&acc_id);
                                });
                            }
                        }
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app.handle())?;
            // 关窗：记忆尺寸/位置；开启"驻留托盘"则隐藏而非退出
            let w2 = win.clone();
            win.on_window_event(move |e| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                    if let (Ok(sz), Ok(pos), Ok(sf)) = (w2.inner_size(), w2.outer_position(), w2.scale_factor()) {
                        let lg = sz.to_logical::<f64>(sf);
                        let pg = pos.to_logical::<f64>(sf);
                        save_prefs_key("win", json!({"w": lg.width, "h": lg.height, "x": pg.x, "y": pg.y}));
                    }
                    if load_prefs().get("close_to_tray").and_then(|v| v.as_bool()).unwrap_or(false) {
                        api.prevent_close();
                        let _ = w2.hide();
                    }
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod archived_quota_tests {
    use super::*;

    #[test]
    fn email_replaces_only_default_titles_and_preserves_manual_labels() {
        let mut store = json!({"accounts":[], "current_id":null});
        let creds = json!({"email":"team@example.invalid", "refresh_token":"new"});
        let created = upsert_account(&mut store, creds.clone(), Some("  "));
        assert_eq!(created["label"], "team@example.invalid");
        let old = json!({"label":"账号 10", "email":"team@example.invalid"});
        assert_eq!(account_view(&old, "")["label"], "team@example.invalid");
        assert_eq!(old["label"], "账号 10");
        assert_eq!(account_title(&json!({"label":"账号 10"})), "账号 10");
        assert_eq!(account_title(&json!({"label":"账号 10 备用", "email":"x@y"})), "账号 10 备用");
        upsert_account(&mut store, creds.clone(), Some("账号 10"));
        let renamed = upsert_account(&mut store, creds, None);
        assert_eq!(account_title(&renamed), "账号 10");
    }

    #[test]
    fn official_add_resolves_a_unique_card_and_does_not_switch_accounts() {
        let mut store = json!({"current_id":"old","accounts":[
            {"id":"old","email":"old@example.invalid","creds":{"refresh_token":"old"}}
        ]});
        let login = json!({"email":"new@example.invalid","refresh_token":"new","access_token":"fixture"});
        assert_eq!(official_login_index(&mut store, login.clone()).unwrap(), 1);
        assert_eq!(store["accounts"][1]["label"], "new@example.invalid");
        store["accounts"][1]["label"] = json!("keep");
        let id = store["accounts"][1]["id"].clone();
        let mut renewed = login.clone();
        renewed["email"] = json!("NEW@example.invalid");
        renewed["refresh_token"] = json!("renewed");
        assert_eq!(official_login_index(&mut store, renewed).unwrap(), 1);
        assert_eq!(store["accounts"][1]["label"], "keep");
        assert_eq!(store["accounts"][1]["id"], id);
        assert_eq!(store["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(store["current_id"], "old");
        let before = store.clone();
        let mut conflict = login;
        conflict["refresh_token"] = json!("old");
        assert!(official_login_index(&mut store, conflict).is_err());
        assert!(official_login_index(&mut store, json!({"email":"missing"})).is_err());
        assert_eq!(store, before);
    }

    #[test]
    fn coalesces_recent_checks_but_not_force_or_expired_results() {
        let now = Instant::now();
        let earlier = now - Duration::from_secs(29);
        assert!(reuse_query(earlier, now, PlanCheck::Manual));
        assert!(reuse_query(earlier, now, PlanCheck::Automatic));
        assert!(!reuse_query(earlier, now, PlanCheck::Force));
        assert!(reuse_query(now, earlier, PlanCheck::Force));
        assert!(!reuse_query(now - Duration::from_secs(30), now, PlanCheck::Manual));
        let mut store = json!({"accounts":[{"id":"same","quota":{"source":"official_cli",
            "fetched_at":"2020-01-01T00:00:00Z","groups":[],"summary_kind":"team"}}]});
        assert_eq!(recent_account_view(&store, 0).unwrap()["reused"], true);
        store["accounts"][0]["quota"]["groups"] = json!([{"buckets":[{"reset":"2020-01-02T00:00:00Z"}]}]);
        assert!(recent_account_view(&store, 0).is_none());
        store["accounts"][0]["quota"]["groups"] = json!([]);
        store["accounts"][0]["quota"]["error"] = json!("verify");
        assert!(recent_account_view(&store, 0).is_none());
    }

    #[test]
    fn only_a_new_successful_official_snapshot_can_satisfy_a_waiting_refresh() {
        let mut quota = json!({"source": "official_cli", "fetched_at": "2026-12-11T18:48:08+08:00"});
        assert!(quota_finished_after(&quota, &json!("2026-12-11T10:46:29Z")));
        assert!(!quota_finished_after(&quota, &json!("2026-12-11T10:48:08Z")));
        assert!(quota_finished_after(&quota, &Value::Null));
        quota["error"] = json!("previous error");
        assert!(!quota_finished_after(&quota, &Value::Null));
        quota["error"] = json!("");
        quota["source"] = json!("archived");
        assert!(!quota_finished_after(&quota, &Value::Null));
    }

    #[test]
    fn low_frequency_attempt_survives_startup_with_the_same_preferences() {
        let start = 1_800_000_000_000i64;
        let mut prefs = json!({});
        prefs[INACTIVE_QUOTA_REFRESH_HOURS] = json!(6);
        assert!(inactive_quota_due(&prefs, start));
        prefs[INACTIVE_QUOTA_LAST_ATTEMPT] = json!(start);
        assert!(!inactive_quota_due(&prefs, start + 3_600_000));
        assert!(inactive_quota_due(&prefs, start + 6 * 3_600_000));
        prefs[INACTIVE_QUOTA_REFRESH_HOURS] = json!(0);
        assert!(!inactive_quota_due(&prefs, start + 24 * 3_600_000));
    }

    #[test]
    fn quota_refresh_requires_an_account_id_on_the_card_route() {
        assert_eq!(route(&Method::Get, "/api/quota", &Value::Null).0, 405);
        assert_eq!(route(&Method::Post, "/api/quota", &json!({"id": ""})).0, 400);
        assert_eq!(route(&Method::Post, "/api/cli-quota/refresh", &Value::Null).0, 404);
    }

    #[test]
    fn quota_matches_unique_native_login_and_ignores_stored_selection() {
        let mut store = json!({"current_id": "old", "accounts": [
            {"id": "old", "email": "old@example.invalid", "creds": {"refresh_token": "older"}},
            {"id": "active", "email": "active@example.invalid", "creds": {"refresh_token": "shared"}}
        ]});
        let login = json!({"email": "ACTIVE@example.invalid", "refresh_token": "rotated"});
        assert_eq!(matching_quota_account(&store, &login), Some(1));
        let conflicting = json!({"email": "ACTIVE@example.invalid", "refresh_token": "older"});
        assert_eq!(matching_quota_account(&store, &conflicting), None);
        assert_eq!(matching_quota_account(&store, &json!({"refresh_token": "shared"})), Some(1));
        assert_eq!(matching_quota_account(&store, &json!({})), None);
        store["accounts"][0]["email"] = json!("active@example.invalid");
        assert_eq!(matching_quota_account(&store, &login), None);
    }

    #[test]
    fn verification_preserves_last_sync_and_scopes_links_to_one_account_and_check() {
        let previous = json!({"tier": "Pro", "fetched_at": "2026-12-11T12:00:00Z", "groups": ["cached"]});
        let url = "https://accounts.google.com/verify?fixture=1";
        let challenge = cloud_code_error::Verification { url: Some(url.to_owned()) };
        let (quota, link) = quota_snapshot(&previous, Usage::VerificationRequired(challenge), 42);
        assert_eq!(quota["groups"], previous["groups"]);
        assert_eq!(quota["fetched_at"], previous["fetched_at"]);
        assert!(!quota.to_string().contains(url));
        assert!(!quota_finished_after(&quota, &Value::Null));
        let mut account = json!({"id": "verify-only", "quota": quota});
        verification_links().insert("verify-only".into(), (42, link.unwrap()));
        assert_eq!(account_view(&account, "")["quota"]["validation_url"], url);
        account["id"] = json!("different");
        assert!(verification_url(&account).is_none());
        account["id"] = json!("verify-only");
        account["quota"]["checked_at_ms"] = json!(43);
        assert!(verification_url(&account).is_none());
        let report = Usage::Report { groups: vec![json!("fresh")], tier: None };
        let (restored, link) = quota_snapshot(&quota, report, 44);
        assert!(link.is_none());
        assert!(restored["error_code"].is_null());
        assert_eq!(restored["groups"], json!(["fresh"]));
        assert!(quota_finished_after(&restored, &Value::Null));
        verification_links().remove("verify-only");
    }

    #[test]
    fn first_query_failure_is_not_a_verified_or_cached_login() {
        let (quota, link) = quota_snapshot(&Value::Null, Usage::RetryRequired("timeout".into()), 500);
        assert!(link.is_none());
        assert!(!quota_finished_after(&quota, &Value::Null));
        assert!(quota["fetched_at"].is_null());
        assert_eq!(quota["error_code"], "QUOTA_RETRY_REQUIRED");
        assert!(!plan_refresh_due(&quota, PlanCheck::Force, 501));
        let (fresh, _) = quota_snapshot(&quota, Usage::Summary { kind:"team", tier:None, notices:vec![] }, 600);
        assert!(quota_finished_after(&fresh, &Value::Null));
        assert!(fresh["error_code"].is_null());
    }

    #[test]
    fn summary_can_authorize_and_replace_percentages_without_reusing_old_plan() {
        let mut account = json!({"id":"team","quota_profile":uuid::Uuid::new_v4().to_string(),
            "quota":{"source":"official_cli","reported_tier":"Ultra","groups":[{"name":"old"}]}});
        let summary = Usage::Summary { kind: "team", tier: None, notices: vec!["gemini_quota"] };
        account["quota"] = quota_snapshot(&account["quota"], summary, 100).0;
        assert!(quota_finished_after(&account["quota"], &Value::Null));
        let view = account_view(&account, "");
        assert_eq!(view["quota_authorized"], true);
        assert_eq!(view["quota"]["summary_kind"], "team");
        assert_eq!(view["quota"]["notices"], json!(["gemini_quota"]));
        assert_eq!(view["quota"]["groups"], json!([]));
        assert_eq!(view["quota"]["tier"], "");
        assert_eq!(view["quota"]["error"], "");
        let report = Usage::Report { groups: vec![json!("normal")], tier: Some("Pro".into()) };
        account["quota"] = quota_snapshot(&account["quota"], report, 200).0;
        let quota = &account_view(&account, "")["quota"];
        assert!(quota["summary_kind"].is_null());
        assert!(quota["notices"].is_null());
        assert_eq!(quota["groups"], json!(["normal"]));
        assert_eq!(quota["tier"], "Pro");
    }

    #[test]
    fn official_reports_do_not_inherit_an_old_subscription() {
        let mut account = json!({"id":"test","plan_type":"ultra-tier",
            "quota":{"source":"official_cli","tier":"Google AI Ultra"}});
        assert_eq!(account_view(&account, "")["quota"]["tier"], "");
        for (tier, expected) in [(None, ""), (Some("Google AI Pro".to_string()), "Google AI Pro"), (None, "Google AI Pro")] {
            let report = Usage::Report { groups: vec![], tier };
            account["quota"] = quota_snapshot(&account["quota"], report, 45).0;
            assert_eq!(account_view(&account, "")["quota"]["tier"], expected);
        }
    }

    #[test]
    fn independent_logins_have_separate_locks_and_reject_stale_checks() {
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let lock = profile_activity(first);
        let mut held = lock.lock().unwrap();
        assert!(profile_activity(first).try_lock().is_err());
        assert!(profile_activity(second).try_lock().is_ok());
        let check = VerifiedLogin {
            account: "demo".into(),
            time: Instant::now() - Duration::from_secs(301),
            revision: [None, None],
        };
        assert!(!check.matches("demo", first));
        assert!(!check.matches("different", first));
        held.verified = Some(check);
        record_login_check(&mut held, first, &json!({"id":"demo","quota":{"error":"verification"}}));
        assert!(held.verified.is_none());
    }

    #[test]
    fn plan_checks_follow_manual_refresh_and_throttle_automatic_queries() {
        let mut quota = json!({"tier":"Google AI Pro","tier_checked_at_ms":1000});
        assert!(plan_refresh_due(&quota, PlanCheck::Force, 1001));
        assert!(!plan_refresh_due(&quota, PlanCheck::Manual, 1001));
        assert!(!plan_refresh_due(&quota, PlanCheck::Manual, 1000 + 3_600_000));
        assert!(plan_refresh_due(&quota, PlanCheck::Manual, 1000 + 86_400_000));
        assert!(!plan_refresh_due(&quota, PlanCheck::Automatic, 1001));
        assert!(plan_refresh_due(&quota, PlanCheck::Automatic, 1000 + 86_400_000));
        quota["tier"] = json!("");
        assert!(plan_refresh_due(&quota, PlanCheck::Automatic, 1000 + 3_600_000));
        quota["error"] = json!("verification");
        assert!(!plan_refresh_due(&quota, PlanCheck::Force, 1001));
    }

    #[test]
    fn quota_view_keeps_verification_recovery_and_excludes_credentials() {
        let mut acc = json!({
            "id": "fixture-account",
            "creds": {"access_token": "fixture-private-access", "refresh_token": "fixture-private-refresh"},
            "quota": {
                "tier": "Google AI Pro", "fetched_at": "fixture-time", "error": "Verify account",
                "error_code": "VALIDATION_REQUIRED", "http_status": 403,
                "validation_url": "https://accounts.google.com/v3/signin/continue?fixture=1"
            }
        });
        let view = account_view(&acc, "");
        assert_eq!(view["quota"]["error_code"], "VALIDATION_REQUIRED");
        assert_eq!(view["quota"]["http_status"], 403);
        assert_eq!(view["quota"]["tier"], "Google AI Pro");
        assert_eq!(view["quota"]["validation_url"], "https://accounts.google.com/v3/signin/continue?fixture=1");
        assert!(!view.to_string().contains("fixture-private"));
        assert!(view.get("creds").is_none());
        acc["quota"]["validation_url"] = json!("https://accounts.google.com.evil.invalid/");
        assert_eq!(account_view(&acc, "")["quota"]["validation_url"], "");
        acc["quota"] = json!({"error": "", "groups": []});
        let quota = &account_view(&acc, "")["quota"];
        assert_eq!(quota["validation_url"], "");
        assert_eq!(quota["error_code"], "");
        assert!(quota["http_status"].is_null());
    }

}

#[cfg(test)]
mod account_identity_tests {
    use super::*;

    fn id_token(email: &str) -> String {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"email": email}).to_string());
        format!("fixture.{payload}.fixture")
    }

    fn saved_store() -> Value {
        json!({"current_id": "known", "accounts": [{"id": "known", "email": "demo@example.invalid",
            "label": "Custom label", "quota": {"groups": ["cached"]},
            "creds": {"email": "demo@example.invalid", "access_token": "new-access", "refresh_token": "new-refresh", "expiry_date": 2000}}]})
    }

    #[test]
    fn shared_login_wins_over_legacy_and_file_even_if_the_legacy_slot_is_newer() {
        let read = |slot| Ok(Some(NativeLogin {
            slot,
            blob: match slot {
                LoginSlot::Unified => json!({"unified":true,"id_token_email":"demo@example.invalid",
                    "token":{"refresh_token":"rotated"}}).to_string(),
                LoginSlot::Legacy => json!({"token":{"refresh_token":"old"}}).to_string(),
            },
            revision: if slot == LoginSlot::Unified { 1 } else { 2 },
        }));
        let entry = preferred_login(read).unwrap().unwrap();
        assert_eq!(entry.slot, LoginSlot::Unified);
        let login = ide_creds_from_blob(&entry.blob).unwrap();
        assert_eq!(login["email"], "demo@example.invalid");
        let mut store = saved_store();
        store["current_id"] = json!("legacy");
        store["accounts"].as_array_mut().unwrap().push(json!({"id":"legacy","email":"old@example.invalid","creds":{"refresh_token":"old"}}));
        let file = json!({"email":"old@example.invalid"});
        assert_eq!(current_account_id(&store, &[Some(login), Some(file)]), Some("known"));
        let legacy = preferred_login(|slot| if slot == LoginSlot::Unified { Ok(None) } else { read(slot) });
        assert_eq!(legacy.unwrap().unwrap().slot, LoginSlot::Legacy);
        assert!(preferred_login(|slot| if slot == LoginSlot::Unified { Err("access denied".into()) } else { read(slot) }).is_err());
    }

    #[test]
    fn unreadable_native_login_cannot_be_treated_as_missing() {
        let entry = NativeLogin { slot: LoginSlot::Unified, blob: "bad-json".into(), revision: 1 };
        assert!(resolve_native_login(&entry).is_err());
        let mut malformed = saved_store()["accounts"][0].clone();
        malformed["creds"]["refresh_token"] = Value::Null;
        assert!(switch_blob(&malformed, LoginSlot::Unified).is_err());
    }

    #[test]
    fn switching_legacy_archives_to_unified_checks_account_and_preserves_native_fields() {
        let mut account = saved_store()["accounts"][0].clone();
        let raw = switch_blob(&account, LoginSlot::Unified).unwrap();
        let mut native: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(native["unified"], true);
        assert_eq!(native["id_token_email"], account["email"]);
        assert_eq!(native["token"]["refresh_token"], account["creds"]["refresh_token"]);
        native["writer_id"] = json!("fixture");
        account["creds"]["_ide_blob"] = json!(native.to_string());
        assert_eq!(switch_blob(&account, LoginSlot::Unified).unwrap(), native.to_string());
        let legacy: Value = serde_json::from_str(&switch_blob(&account, LoginSlot::Legacy).unwrap()).unwrap();
        assert!(legacy.get("unified").is_none() && legacy.get("writer_id").is_none());
        assert_eq!(legacy["token"], native["token"]);
        assert_eq!(legacy["id_token_email"], account["email"]);
        native["id_token_email"] = json!("other@example.invalid");
        account["creds"]["_ide_blob"] = json!(native.to_string());
        assert!(switch_blob(&account, LoginSlot::Unified).is_err());
        native["id_token"] = json!(id_token("demo@example.invalid"));
        assert!(ide_creds_from_blob(&native.to_string()).is_none());
    }

    #[test]
    fn reads_identity_from_both_ide_blob_layouts_and_keeps_it_after_refresh() {
        for nested in [false, true] {
            let token = id_token("demo@example.invalid");
            let mut blob = json!({"auth_method": "consumer", "token": {
                "access_token": "fixture-access", "refresh_token": "fixture-refresh"}});
            if nested { blob["token"]["id_token"] = json!(token); }
            else { blob["id_token"] = json!(token); }
            let original = blob.to_string();
            let creds = ide_creds_from_blob(&original).unwrap();
            assert_eq!(creds["email"], "demo@example.invalid");
            assert_eq!(blob_from_creds(&creds, false), original);
            assert_eq!(ide_creds_from_blob(&blob_from_creds(&creds, true)).unwrap()["email"], "demo@example.invalid");
        }
    }

    #[test]
    fn an_expired_ide_snapshot_does_not_replace_a_newer_login_or_duplicate_it() {
        let mut store = saved_store();
        let before = store.clone();
        let creds = json!({"email": "demo@example.invalid", "access_token": "old-access",
            "refresh_token": "old-refresh", "expiry_date": 1000, "_source": "ide"});
        for _ in 0..3 {
            assert_eq!(reconcile_snapshot_account(&mut store, creds.clone(), None), Some(json!("known")));
            assert_eq!(store, before);
        }
    }

    #[test]
    fn unidentifiable_startup_snapshots_are_not_added() {
        let mut store = saved_store();
        let before = store.clone();
        for email in [Value::Null, json!(""), json!("   ")] {
            assert!(reconcile_snapshot_account(&mut store, json!({"email": email,
                "access_token": "unknown-access", "refresh_token": "unknown-refresh"}), None).is_none());
            assert_eq!(store, before);
        }
    }

    #[test]
    fn known_refresh_tokens_and_new_identities_reconcile_without_losing_metadata() {
        let mut store = saved_store();
        let creds = json!({"access_token": "refreshed-access", "refresh_token": "new-refresh", "expiry_date": 3000});
        assert_eq!(reconcile_snapshot_account(&mut store, creds, None), Some(json!("known")));
        assert_eq!(store["accounts"][0]["creds"]["email"], "demo@example.invalid");
        assert_eq!(store["accounts"][0]["label"], "Custom label");
        assert_eq!(store["accounts"][0]["quota"]["groups"], json!(["cached"]));
        let known = store["accounts"][0].clone();
        let creds = json!({"email": "another@example.invalid", "access_token": "another-access", "refresh_token": "another-refresh"});
        assert!(reconcile_snapshot_account(&mut store, creds.clone(), None).is_some());
        assert!(reconcile_snapshot_account(&mut store, creds, None).is_some());
        assert_eq!(store["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(store["accounts"][0], known);
        assert_eq!(store["current_id"], "known");
    }

    #[test]
    fn collected_snapshots_preserve_newer_credentials_and_reject_conflicting_identities() {
        let mut store = saved_store();
        let fresh_creds = store["accounts"][0]["creds"].clone();
        let old_snapshot = json!({"email": "DEMO@example.invalid", "access_token": "old-access",
            "refresh_token": "old-refresh", "expiry_date": 1000});
        // Add Current can set a label; switch/boot collection passes no label.
        assert_eq!(reconcile_snapshot_account(&mut store, old_snapshot.clone(), Some("Updated label")), Some(json!("known")));
        assert_eq!(reconcile_snapshot_account(&mut store, old_snapshot, None), Some(json!("known")));
        assert_eq!(store["accounts"][0]["creds"], fresh_creds);
        assert_eq!(store["accounts"][0]["email"], "demo@example.invalid");
        assert_eq!(store["accounts"][0]["label"], "Updated label");
        let before = store.clone();
        let conflict = json!({"email": "other@example.invalid", "access_token": "mismatched-access",
            "refresh_token": "new-refresh", "expiry_date": 4000});
        assert!(reconcile_snapshot_account(&mut store, conflict, None).is_none());
        assert_eq!(store, before);
    }
}

#[cfg(test)]
mod oauth_config_tests {
    use super::*;

    #[test]
    fn configuration_preserves_order_and_requires_complete_pairs() {
        let config = json!({
            "antigravity": {"client_id": "fake-a", "client_secret": "fake-secret-a"},
            "gemini-cli": {"client_id": "fake-g", "client_secret": "fake-secret-g"}
        });
        let clients = select_oauth_clients(&config, |_| None);
        assert_eq!(clients.iter().map(|c| c.key).collect::<Vec<_>>(), vec!["antigravity", "gemini-cli"]);
        let clients = select_oauth_clients(&config, |name| match name {
            "AGY_ANTIGRAVITY_CLIENT_SECRET" => Some(" ".into()),
            "AGY_GEMINI_CLIENT_ID" => Some(" fake-override ".into()),
            "AGY_GEMINI_CLIENT_SECRET" => Some("fake-override-secret".into()),
            _ => None,
        });
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].key, "gemini-cli");
        assert_eq!(clients[0].client_id, "fake-override");
        assert!(select_oauth_clients(&Value::Null, |_| None).is_empty());
        let partial = select_oauth_clients(&config, |name| {
            (name == "AGY_ANTIGRAVITY_CLIENT_ID").then(|| "fake-partial".into())
        });
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].key, "gemini-cli");
        assert!(select_login_client(&partial).is_err());
        let complete = select_oauth_clients(&config, |_| None);
        assert_eq!(select_login_client(&complete).unwrap().key, "antigravity");
    }
}

#[cfg(test)]
mod account_order_tests {
    use super::*;

    #[test]
    fn persists_order_without_changing_other_data_and_reports_failure() {
        let dir = std::env::temp_dir().join(format!("agy-order-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let prefs = dir.join("prefs.json");
        let store_path = dir.join("accounts.json");
        let store = json!({"current_id": "a", "accounts": [{"id":"a"}, {"id":"b"}, {"id":"c"}]});
        atomic_write_json(&store_path, &store).unwrap();
        let before = std::fs::read(&store_path).unwrap();
        atomic_write_json(&prefs, &json!({"theme":"dark", "lang":"en", "account_order":["c", "a", "old"]})).unwrap();
        assert_eq!(save_account_order_at(&prefs, &store, &json!(["b", "b", "unknown"])).unwrap(), vec!["b", "c", "a"]);
        assert_eq!(read_json(&prefs).unwrap(), json!({"theme":"dark", "lang":"en", "account_order":["b", "c", "a"]}));
        assert_eq!(std::fs::read(&store_path).unwrap(), before);

        // A file cannot be a parent directory, including when running with elevated privileges.
        assert!(save_account_order_at(&store_path.join("prefs.json"), &store, &json!(["a"])).is_err());
        assert_eq!(std::fs::read(&store_path).unwrap(), before);
        assert_eq!(read_json(&prefs).unwrap()["account_order"], json!(["b", "c", "a"]));

        atomic_write_json(&prefs, &json!(["invalid prefs object"])).unwrap();
        assert_eq!(save_account_order_at(&prefs, &store, &json!(["c"])).unwrap(), vec!["c", "a", "b"]);
        assert_eq!(read_json(&prefs).unwrap(), json!({"account_order":["c", "a", "b"]}));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalizes_requested_then_preferred_then_live() {
        let store = json!({"accounts": [{"id":"a"}, {"id":"b"}, {"id":"c"}, {"id":"d"}]});
        assert_eq!(normalize_account_order(&store, &json!(["b", "stale", "b"]), &json!(["c", "a", "deleted"])), vec!["b", "c", "a", "d"]);
        assert_eq!(normalize_account_order(&store, &Value::Null, &json!(["c", "a"])), vec!["c", "a", "b", "d"]);
    }
}

#[cfg(test)]
mod archive_protection_tests {
    use super::*;
    #[test]
    fn missing_and_invalid_archives_fail_closed_without_changing_files() {
        let dir = std::env::temp_dir().join(format!("agy-archive-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let archive = dir.join("accounts.json");
        let prefs = dir.join("prefs.json");
        assert_eq!(load_store_at(&archive, &prefs).unwrap()["accounts"], json!([]));
        std::fs::write(&prefs, br#"{"account_order":["prior"]}"#).unwrap();
        assert!(load_store_at(&archive, &prefs).unwrap_err().contains("历史账号"));
        assert!(!archive.exists());
        std::fs::write(&prefs, b"{}").unwrap();
        let backup = archive.with_extension("json.bak");
        std::fs::write(&backup, b"backup evidence").unwrap();
        assert!(load_store_at(&archive, &prefs).unwrap_err().contains("备份"));
        std::fs::remove_file(&backup).unwrap();
        for bytes in [b"{".as_slice(), br#"{"accounts":[],"current_id":4}"#.as_slice(), br#"{"accounts":{}}"#.as_slice(), br#"{"accounts":[{}],"current_id":null}"#.as_slice()] {
            std::fs::write(&archive, bytes).unwrap();
            assert!(load_store_at(&archive, &prefs).is_err());
            assert_eq!(std::fs::read(&archive).unwrap(), bytes);
        }
        std::fs::write(&archive, br#"{"accounts":[],"current_id":null}"#).unwrap();
        let previous = load_store_at(&archive, &prefs).unwrap();
        let next = json!({"accounts":[{"id":"new", "creds":{}}], "current_id":"new"});
        save_store_at(&archive, &prefs, &next).unwrap();
        assert_eq!(read_json(&backup).unwrap(), previous);
        assert_eq!(read_json(&archive).unwrap(), next);
        std::fs::remove_file(&backup).unwrap();
        std::fs::write(&archive, b"{").unwrap();
        assert!(save_store_at(&archive, &prefs, &next).is_err());
        assert_eq!(std::fs::read(&archive).unwrap(), b"{");
        std::fs::remove_file(&archive).unwrap();
        std::fs::write(&prefs, b"{").unwrap();
        assert!(load_store_at(&archive, &prefs).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
