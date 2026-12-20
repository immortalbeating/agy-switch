use crate::cloud_code_error::{verification_from_failure, Verification};
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW,
    SetInformationJobObject, JobObjectExtendedLimitInformation,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE};

const OUTPUT_LIMIT: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FILE_STORAGE_ENV: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
const FILE_STORAGE_LOG: &str = "Using file-based token storage because AGY_CLI_FORCE_FILE_TOKEN_STORAGE is set";

fn cli_data_dir(profile: &Path) -> PathBuf {
    profile.join(".gemini").join("antigravity-cli")
}

fn locate_cli() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(base).join("agy").join("bin").join("agy.exe");
        if candidate.is_absolute() && candidate.is_file() { return Some(candidate); }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("agy.exe"))
        .find(|candidate| candidate.is_file()))
}

fn parse_report(output: &[u8]) -> Result<Usage, String> {
    let root: Value = serde_json::from_slice(output).map_err(|_| "官方 CLI 返回的 JSON 无效".to_string())?;
    if root["status"] != "SUCCESS" || root["command"]["name"] != "usage" {
        return Err("官方 CLI 未返回成功的 usage 结果".into());
    }
    let data = &root["command"]["data"];
    let groups: &[Value] = match &data["groups"] {
        Value::Array(groups) => groups,
        Value::Null if data["summary"].as_str().is_some_and(|s| !s.trim().is_empty()) => &[],
        _ => return Err("官方 CLI 返回的配额格式无效".into()),
    };
    let tier = data["tier"].as_str().map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 80 && !name.chars().any(char::is_control))
        .map(str::to_owned);
    let normalized: Vec<Value> = groups.iter().filter_map(|group| {
        let name = group["name"].as_str().filter(|name| !name.trim().is_empty())?;
        let buckets: Vec<Value> = group["buckets"].as_array()?.iter().filter_map(|bucket| {
            let window = bucket["window"].as_str().filter(|window| !window.trim().is_empty())?;
            let fraction = bucket["remaining_fraction"].as_f64()
                .filter(|fraction| (0.0..=1.0).contains(fraction))?;
            let mut value = json!({"window": if window == "weekly" { "week" } else { window }, "pct": fraction * 100.0});
            if let Some(reset) = bucket["reset_time"].as_str()
                .filter(|reset| chrono::DateTime::parse_from_rfc3339(reset).is_ok())
            {
                value["reset"] = json!(reset);
            }
            Some(value)
        }).collect();
        (!buckets.is_empty()).then(|| json!({"name": name, "buckets": buckets}))
    }).collect();
    if !normalized.is_empty() {
        return Ok(Usage::Report { groups: normalized, tier });
    }

    // A successful usage command can report only an informational entitlement.
    // Do not infer a Team seat from an empty list, or accept corrupt percentages.
    for group in groups {
        let valid = group["name"].as_str().is_some_and(|s| !s.trim().is_empty())
            && match &group["buckets"] {
                Value::Null => true,
                Value::Array(items) => items.iter().all(|b| b.is_object() && b.get("remaining_fraction").is_none()),
                _ => false,
            };
        if !valid { return Err("官方 CLI 返回的配额格式无效".into()); }
    }
    // Only forward known labels. Never persist free-form CLI messages or raw JSON.
    let kind = groups.iter().filter_map(|g| g["name"].as_str())
        .chain(data["summary"].as_str())
        .find_map(|name| match name.trim().to_ascii_lowercase().as_str() {
            "gemini teams quota" | "gemini team quota" => Some("team"),
            "workspace ai credits" => Some("workspace"),
            "antigravity starter quota" | "starter quota" => Some("starter"),
            _ => None,
        }).unwrap_or("unspecified");
    // Some Team responses contain just model-specific descriptions. Only
    // translate recognized statements, never infer that overages are enabled.
    let mut notices = Vec::new();
    for group in groups {
        let name = group["name"].as_str().unwrap_or("").trim();
        let description = group["description"].as_str().unwrap_or("").trim();
        let notice = match name {
            "Gemini Models" if description.starts_with("Your Gemini usage draws from your quota, with optional pay-as-you-go overages managed by your administrator.") => "gemini_quota",
            "Third-Party Models" if description.starts_with("Not included in base quota. Usage is billed pay-as-you-go.") => "third_party_payg",
            _ => continue,
        };
        if !notices.contains(&notice) { notices.push(notice); }
    }
    Ok(Usage::Summary { kind, tier, notices })
}

fn cli_command(workdir: &Path) -> Result<Command, String> {
    let executable = locate_cli().ok_or_else(|| "未找到官方 agy.exe".to_string())?;
    Ok(command_for(&executable, workdir))
}

fn command_for(executable: &Path, workdir: &Path) -> Command {
    let mut command = Command::new(executable);
    for key in ["AGY_ADC_AUTH", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_API_KEY", "GEMINI_API_KEY",
        "GOOGLE_GENAI_USE_VERTEXAI", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION",
        "GEMINI_DIR", "GEMINI_HOME", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY",
        "AGY_ACP_FORCE_FILE_STORAGE", FILE_STORAGE_ENV]
    {
        command.env_remove(key);
    }
    command.current_dir(workdir).env("HOME", workdir).env("USERPROFILE", workdir)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command
}

fn profile_command(executable: &Path, profile: &Path) -> Command {
    let mut command = command_for(executable, profile);
    // The official CLI owns the credential file in this home. Both commands
    // use the same directory and the native file-storage option.
    command.env("GEMINI_HOME", profile.join(".gemini")).env(FILE_STORAGE_ENV, "1");
    command
}

struct UsageOutput {
    pid: u32,
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_usage(mut command: Command) -> Result<UsageOutput, String> {
    command.args(["usage", "--json"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .creation_flags(0x0800_0000);
    let mut child = command.spawn().map_err(|_| "无法启动官方 agy.exe".to_string())?;
    let (tx, rx) = mpsc::channel();
    for (is_stdout, mut pipe) in [(true, Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>), (false, Box::new(child.stderr.take().unwrap()) as Box<dyn Read + Send>)] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let result = (&mut pipe).take((OUTPUT_LIMIT + 1) as u64).read_to_end(&mut data);
            let _ = tx.send((is_stdout, result.is_ok(), data));
        });
    }
    drop(tx);
    let deadline = Instant::now() + TIMEOUT;
    let mut stdout = None;
    let mut stderr = None;
    let mut status = None;
    loop {
        while let Ok((is_stdout, ok, data)) = rx.try_recv() {
            if !ok || data.len() > OUTPUT_LIMIT {
                let _ = child.kill(); let _ = child.wait();
                return Err("官方 CLI 输出过大或读取失败".into());
            }
            if is_stdout { stdout = Some(data); } else { stderr = Some(data); }
        }
        if status.is_none() {
            status = match child.try_wait() {
                Ok(status) => status,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("无法读取官方 CLI 运行状态".into());
                }
            };
        }
        if let (Some(exit), Some(out), Some(err)) = (status, stdout.as_ref(), stderr.as_ref()) {
            return Ok(UsageOutput { pid: child.id(), status: exit, stdout: out.clone(), stderr: err.clone() });
        }
        if Instant::now() >= deadline {
            let _ = child.kill(); let _ = child.wait();
            return Err("官方 CLI 查询超时".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub enum Usage {
    Report { groups: Vec<Value>, tier: Option<String> },
    Summary { kind: &'static str, tier: Option<String>, notices: Vec<&'static str> },
    // Only produced at first bind. Never accepted as a successful switch check.
    RetryRequired(String),
    VerificationRequired(Verification),
}

fn current_process_log(log: &str, pid: u32) -> &str {
    let Some((_, rest)) = log.rsplit_once("Starting language server process with pid ") else {
        return "";
    };
    if rest.lines().next().and_then(|line| line.trim().parse().ok()) == Some(pid) {
        rest
    } else {
        ""
    }
}

fn parse_usage(output: UsageOutput, workdir: &Path, independent: bool) -> Result<Usage, String> {
    if output.status.success() {
        return parse_report(&output.stdout);
    }
    // The CLI may omit the verification link from stderr but include the full
    // Google response in its own log. Another running CLI can replace cli.log.
    let log = cli_log_tail(workdir).unwrap_or_default();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(challenge) = verification_from_failure(&[&stdout, &stderr, current_process_log(&log, output.pid)]) {
        return Ok(Usage::VerificationRequired(challenge));
    }
    if independent && sign_in_required(&output) {
        return Err("此账号的独立登录需要更新，请从账号菜单重新授权额度查询".into());
    }
    Err("官方 CLI 查询失败，请检查 agy 登录状态".into())
}

pub fn query(workdir: &Path) -> Result<Usage, String> {
    parse_usage(run_usage(cli_command(workdir)?)?, workdir, false)
}

fn cli_log_tail(profile: &Path) -> Option<String> {
    let mut file = std::fs::File::open(cli_data_dir(profile).join("cli.log")).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(OUTPUT_LIMIT as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(OUTPUT_LIMIT as u64).read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}

fn storage_log_marker(profile: &Path) -> Option<String> {
    cli_log_tail(profile)?.lines().rev()
        .find(|line| line.contains(FILE_STORAGE_LOG)).map(str::to_owned)
}

fn run_profile_usage(executable: &Path, profile: &Path) -> Result<UsageOutput, String> {
    let previous = storage_log_marker(profile);
    let output = run_usage(profile_command(executable, profile))?;
    let marker = storage_log_marker(profile);
    if marker.is_none() || marker == previous {
        return Err("未能确认官方 CLI 使用独立登录，已保留上次额度".into());
    }
    Ok(output)
}

fn sign_in_required(output: &UsageOutput) -> bool {
    [&output.stdout, &output.stderr].into_iter().any(|stream| {
        let message = String::from_utf8_lossy(stream).to_ascii_lowercase();
        message.contains("please sign in") || message.contains("not authenticated")
    })
}

pub fn query_profile(profile: &Path) -> Result<Usage, String> {
    let executable = locate_cli().ok_or_else(|| "未找到官方 agy.exe".to_string())?;
    let output = run_profile_usage(&executable, profile)?;
    parse_usage(output, profile, true)
}

#[derive(serde::Deserialize)]
struct ProfileIdentity {
    id_token_email: String,
}

const LOGIN_FILES: [&str; 2] = ["antigravity-oauth-token", "jetski-standalone-oauth-token"];
pub type LoginRevision = [Option<(std::time::SystemTime, u64)>; 2];

// Retain only file metadata for the short-lived switch check.
pub fn login_revision(profile: &Path) -> Option<LoginRevision> {
    let folder = cli_data_dir(profile);
    let mut revision = [None; 2];
    for (index, name) in LOGIN_FILES.iter().enumerate() {
        match std::fs::metadata(folder.join(name)) {
            Ok(file) if file.is_file() => revision[index] = Some((file.modified().ok()?, file.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return None,
        }
    }
    revision.iter().any(Option::is_some).then_some(revision)
}

pub fn profile_email(profile: &Path) -> Option<String> {
    // Quota reads and identity checks only need the address.
    let folder = cli_data_dir(profile);
    let mut identities = LOGIN_FILES.into_iter()
        .filter_map(|name| std::fs::File::open(folder.join(name)).ok())
        .map(|file| serde_json::from_reader::<_, ProfileIdentity>(file.take(OUTPUT_LIMIT as u64)).ok());
    let email = identities.next()??.id_token_email.trim().to_owned();
    let agrees = identities.all(|identity| identity.is_some_and(|identity|
        identity.id_token_email.trim().eq_ignore_ascii_case(&email)));
    (!email.is_empty() && agrees).then_some(email)
}

// For an explicit switch or for validating an official login before archiving.
// Never send the authentication payload to the webview or store it in a log.
pub fn login_for_switch(profile: &Path, email: &str) -> Result<String, String> {
    let folder = cli_data_dir(profile);
    let mut login = None;
    for name in LOGIN_FILES {
        let path = folder.join(name);
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file.take(OUTPUT_LIMIT as u64 + 1),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("无法读取该账号的独立登录".into()),
        };
        let mut raw = String::new();
        file.read_to_string(&mut raw).map_err(|_| "无法读取该账号的独立登录")?;
        let value: Value = serde_json::from_str(&raw).map_err(|_| "独立登录数据无效，请重新授权")?;
        if raw.len() > OUTPUT_LIMIT || email.trim().is_empty()
            || !value["id_token_email"].as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case(email))
            || value["auth_method"] != "consumer"
            || !value["token"]["refresh_token"].as_str().is_some_and(|s| !s.is_empty())
            || !value["token"]["access_token"].as_str().is_some_and(|s| !s.is_empty())
        {
            return Err("独立登录与目标账号不匹配或不完整，请重新授权".into());
        }
        login.get_or_insert(raw);
    }
    login.ok_or_else(|| "独立登录已失效，请重新授权".into())
}

struct LoginJob(HANDLE);

impl LoginJob {
    fn new() -> Result<Self, String> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() { return Err("无法创建独立登录进程".into()); }
        let job = Self(handle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe { SetInformationJobObject(job.0, JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), std::mem::size_of_val(&limits) as u32) };
        if ok == 0 { return Err("无法配置独立登录进程".into()); }
        Ok(job)
    }
}

impl Drop for LoginJob {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0); }
    }
}

fn plan_file(id: uuid::Uuid) -> PathBuf {
    std::env::temp_dir().join(format!("agy-switch-plan-{}", id.simple()))
}

fn matching_plan(payload: &Value, email: &str) -> Option<String> {
    let actual = payload["email"].as_str()?.trim();
    if actual.is_empty() || !actual.eq_ignore_ascii_case(email.trim()) { return None; }
    let tier = payload["plan_tier"].as_str()?.trim();
    if tier.is_empty() || tier.len() > 80 || tier.chars().any(char::is_control) { return None; }
    Some(tier.to_owned())
}

// Invoked by the official statusLine command. Discard all other session data.
pub fn report_plan() -> Option<()> {
    let id = uuid::Uuid::parse_str(&std::env::var("AGY_SWITCH_PLAN_ID").ok()?).ok()?;
    let email = std::env::var("AGY_SWITCH_PLAN_EMAIL").ok()?;
    let payload: Value = serde_json::from_reader(std::io::stdin().take(OUTPUT_LIMIT as u64)).ok()?;
    let tier = matching_plan(&payload, &email)?;
    let mut file = std::fs::File::create_new(plan_file(id)).ok()?;
    writeln!(file, "{tier}").ok()
}

/// The non-interactive usage report lacks plan_tier. Ask the official TUI for
/// its initial status via a session-only override, without submitting a prompt.
pub fn query_plan(dir: &Path, independent: bool, email: &str, mut interrupted: impl FnMut() -> bool) -> Option<String> {
    if interrupted() { return None; }
    let exe = locate_cli()?;
    let previous = independent.then(|| storage_log_marker(dir));
    let mut command = if independent { profile_command(&exe, dir) } else { command_for(&exe, dir) };
    let id = uuid::Uuid::new_v4();
    let path = plan_file(id);
    let settings = json!({"statusLine":{
        "type":"command", "enabled":true,
        "command":"if defined AGY_SWITCH_REPORTER %AGY_SWITCH_REPORTER% --report-plan"
    }});
    let job = LoginJob::new().ok()?;
    let mut child = command.arg("--settings").arg(settings.to_string())
        .env("AGY_SWITCH_REPORTER", format!("\"{}\"", std::env::current_exe().ok()?.to_str()?))
        .env("AGY_SWITCH_PLAN_ID", id.to_string()).env("AGY_SWITCH_PLAN_EMAIL", email)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .creation_flags(0x0800_0000).spawn().ok()?;
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut tier = None;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        if interrupted() { break; }
        if let Ok(value) = std::fs::read_to_string(&path) {
            if let Some(line) = value.strip_suffix('\n') {
                tier = Some(line.to_owned());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(job);
    let _ = child.wait();
    let _ = std::fs::remove_file(path);
    if let Some(before) = previous {
        let marker = storage_log_marker(dir);
        if marker.is_none() || marker == before { return None; }
    }
    tier
}

pub fn authorize_profile(profile: &Path, cancelled: &AtomicBool) -> Result<(), String> {
    let executable = locate_cli().ok_or_else(|| "未找到官方 agy.exe".to_string())?;
    let probe = run_profile_usage(&executable, profile)?;
    if probe.status.success() || !sign_in_required(&probe) {
        return Err("无法确认新实例处于未登录状态，未启动账号授权".into());
    }

    if cancelled.load(Ordering::Relaxed) { return Err("账号授权已取消".into()); }
    let job = LoginJob::new()?;
    let mut command = profile_command(&executable, profile);
    let mut child = command.args(["acp", "--login", "--gemini-dir"])
        .arg(profile.join(".gemini"))
        .args(["--app-data-dir", "antigravity-cli"])
        .creation_flags(0x0000_0010)
        .spawn().map_err(|_| "无法打开官方 Antigravity 登录窗口".to_string())?;
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err("无法安全管理官方登录窗口，请重试".into());
    }
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            drop(job);
            let _ = child.wait();
            return Err("账号授权已取消".into());
        }
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => return Ok(()),
            Ok(Some(_)) => return Err("官方登录未完成，请从账号菜单重试".into()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(400)),
            _ => {
                drop(job);
                let _ = child.wait();
                return Err("等待官方登录超时，请重试".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_requires_a_matching_signed_in_email_and_explicit_tier() {
        let email = "profile@example.invalid";
        assert!(matching_plan(&json!({"email":email,"agent_state":"initializing"}), email).is_none());
        let report = json!({"email":"PROFILE@example.invalid","plan_tier":"Google AI Pro"});
        assert_eq!(matching_plan(&report, email).as_deref(), Some("Google AI Pro"));
        assert!(matching_plan(&report, "other@example.invalid").is_none());
        assert!(matching_plan(&json!({"plan_tier":"Google AI Ultra"}), email).is_none());
    }
    #[test]
    fn failed_usage_reads_the_matching_google_challenge_before_sign_in_fallback() {
        use std::os::windows::process::ExitStatusExt;
        let profile = std::env::temp_dir().join(format!("agy-challenge-{}", uuid::Uuid::new_v4()));
        let data = cli_data_dir(&profile);
        std::fs::create_dir_all(&data).unwrap();
        let log = data.join("cli.log");
        std::fs::write(&log, r#"I1217 server.go:3675] Starting language server process with pid 1234
E1217 http_helpers.go:1104] Failed to make code assist backend request: {
  "error": {
    "code": 403, "message": "Verify your account to continue.", "status": "PERMISSION_DENIED",
    "details": [{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED",
                 "metadata":{"validation_url":"https://accounts.google.com/verify?x=1\u0026y=2"}}]
  }
}
W1217 next line"#).unwrap();
        let failure = |pid| UsageOutput {
            pid, status: ExitStatus::from_raw(1), stdout: vec![], stderr: b"Please sign in".to_vec(),
        };
        let match_result = parse_usage(failure(1234), &profile, true);
        let other_result = parse_usage(failure(12345), &profile, true);
        std::fs::remove_file(log).unwrap();
        std::fs::remove_dir(data).unwrap();
        std::fs::remove_dir(profile.join(".gemini")).unwrap();
        std::fs::remove_dir(profile).unwrap();
        let Usage::VerificationRequired(challenge) = match_result.unwrap() else { panic!("expected a challenge") };
        assert_eq!(challenge.url.as_deref(), Some("https://accounts.google.com/verify?x=1&y=2"));
        assert!(matches!(other_result, Err(error) if error.contains("重新授权")));
    }

    #[test]
    fn only_reads_verification_details_for_the_launched_process() {
        let log = "Starting language server process with pid 4321\r\nVALIDATION_REQUIRED\n";
        assert_eq!(current_process_log(log, 432), "");
        assert!(current_process_log(log, 4321).contains("VALIDATION_REQUIRED"));
        let replaced = format!("{log}Starting language server process with pid 9876\nUnrelated failure");
        assert_eq!(current_process_log(&replaced, 4321), "");
        assert!(!current_process_log(&replaced, 9876).contains("VALIDATION_REQUIRED"));
    }

    #[test]
    fn normalizes_official_fixture_and_preserves_unknown_windows() {
        let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.35,"reset_time":"2026-12-11T12:00:00Z"},{"window":"5h","remaining_fraction":1},{"window":"daily","remaining_fraction":0},{"window":"monthly"}]}]}}});
        let Usage::Report { groups, tier } = parse_report(&serde_json::to_vec(&fixture).unwrap()).unwrap() else { panic!("expected report") };
        assert!(tier.is_none());
        assert_eq!(groups[0]["buckets"], json!([{"window":"week","pct":35.0,"reset":"2026-12-11T12:00:00Z"},{"window":"5h","pct":100.0},{"window":"daily","pct":0.0}]));
    }
    #[test]
    fn accepts_summary_only_success_without_inventing_percentages_or_tiers() {
        for (data, expected, expected_tier) in [
            (json!({"groups":[]}), "unspecified", None),
            (json!({"summary":"Gemini Teams Quota"}), "team", None),
            (json!({"groups":[{"name":"Gemini Teams Quota","buckets":[]}],
                "tier":"Gemini Team Standard"}), "team", Some("Gemini Team Standard")),
            (json!({"groups":[{"name":"Workspace AI Credits"}]}), "workspace", None),
            (json!({"groups":[], "summary":"Antigravity Starter Quota"}), "starter", None),
            (json!({"groups":[{"name":"Unrecognized group","buckets":[{"window":"daily","count":3}]}]}), "unspecified", None),
        ] {
            let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":data}});
            let Usage::Summary { kind, tier, .. } = parse_report(&serde_json::to_vec(&fixture).unwrap()).unwrap()
                else { panic!("expected an informational summary") };
            assert_eq!(kind, expected);
            assert_eq!(tier.as_deref(), expected_tier);
        }
    }

    #[test]
    fn translates_only_official_model_notices_with_no_percentages() {
        let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models","description":"Your Gemini usage draws from your quota, with optional pay-as-you-go overages managed by your administrator. Contact your administrator for usage details.","buckets":[]},
            {"name":"Third-Party Models","description":"Not included in base quota. Usage is billed pay-as-you-go. Contact your administrator for access.","buckets":[]},
            {"name":"Unknown","description":"ignore","buckets":[]}
        ]}}});
        let Usage::Summary { notices, .. } = parse_report(&serde_json::to_vec(&fixture).unwrap()).unwrap()
            else { panic!("missing notices") };
        assert_eq!(notices, ["gemini_quota", "third_party_payg"]);
    }

    #[test]
    fn invalid_usage_cannot_become_a_summary() {
        for groups in [Value::Null, json!({}), json!([null]), json!([{"name":"x","buckets":42}])] {
            let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":groups}}});
            assert!(parse_report(&serde_json::to_vec(&fixture).unwrap()).is_err());
        }
        assert!(parse_report(br#"{"status":"ERROR","command":{"name":"usage","data":{"groups":[]}}}"#).is_err());
        assert!(parse_report(br#"{"status":"SUCCESS","command":{"name":"login","data":{"groups":[]}}}"#).is_err());
    }

    #[test]
    fn rejects_invalid_status_and_fraction() {
        assert!(parse_report(br#"{"status":"ERROR"}"#).is_err());
        for fraction in [json!(-0.1), json!(1.1), json!("0.5"), Value::Null] {
            let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"x","buckets":[{"window":"weekly","remaining_fraction":fraction}]}]}}});
            assert!(parse_report(&serde_json::to_vec(&fixture).unwrap()).is_err());
        }
    }

    #[test]
    fn switch_requires_a_complete_consumer_login_with_matching_email() {
        let profile = std::env::temp_dir().join(format!("agy-switch-test-{}", uuid::Uuid::new_v4()));
        let data = cli_data_dir(&profile);
        std::fs::create_dir_all(&data).unwrap();
        let path = data.join("antigravity-oauth-token");
        assert!(login_revision(&profile).is_none());
        let email = "demo@example.invalid";
        let mut info = json!({"id_token_email":email,"auth_method":"consumer","token":{"access_token":"fixture"}});
        std::fs::write(&path, info.to_string()).unwrap();
        let revision = login_revision(&profile).unwrap();
        assert!(login_for_switch(&profile, email).is_err());
        info["token"]["refresh_token"] = json!("fixture");
        std::fs::write(&path, info.to_string()).unwrap();
        assert_ne!(login_revision(&profile).unwrap(), revision);
        assert!(login_for_switch(&profile, "other@example.invalid").is_err());
        assert!(login_for_switch(&profile, email).is_ok());
        let other = data.join("jetski-standalone-oauth-token");
        info["id_token_email"] = json!("other@example.invalid");
        std::fs::write(&other, info.to_string()).unwrap();
        assert!(login_for_switch(&profile, email).is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(other).unwrap();
        std::fs::remove_dir(data).unwrap();
        std::fs::remove_dir(profile.join(".gemini")).unwrap();
        std::fs::remove_dir(profile).unwrap();
    }

    #[test]
    fn checks_only_the_email_in_the_profile_created_by_the_cli() {
        let profile = std::env::temp_dir().join(format!("agy-profile-test-{}", uuid::Uuid::new_v4()));
        let data = cli_data_dir(&profile);
        std::fs::create_dir_all(&data).unwrap();
        assert!(profile_email(&profile).is_none());
        std::fs::write(data.join("antigravity-oauth-token"), br#"{"id_token_email":" login@example.invalid ","token":{"refresh_token":"fixture"}}"#).unwrap();
        assert_eq!(profile_email(&profile).as_deref(), Some("login@example.invalid"));
        std::fs::write(data.join("jetski-standalone-oauth-token"), br#"{"id_token_email":"another@example.invalid"}"#).unwrap();
        assert!(profile_email(&profile).is_none());
        std::fs::remove_file(data.join("antigravity-oauth-token")).unwrap();
        std::fs::remove_file(data.join("jetski-standalone-oauth-token")).unwrap();
        std::fs::remove_dir(data).unwrap();
        std::fs::remove_dir(profile.join(".gemini")).unwrap();
        std::fs::remove_dir(profile).unwrap();
    }
}
