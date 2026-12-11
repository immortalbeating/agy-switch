use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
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

fn parse_groups(output: &[u8]) -> Result<Vec<Value>, String> {
    let root: Value = serde_json::from_slice(output).map_err(|_| "官方 CLI 返回的 JSON 无效".to_string())?;
    if root["status"] != "SUCCESS" || root["command"]["name"] != "usage" {
        return Err("官方 CLI 未返回成功的 usage 结果".into());
    }
    let groups = root["command"]["data"]["groups"].as_array()
        .ok_or_else(|| "官方 CLI 返回的配额格式无效".to_string())?;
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
    if normalized.is_empty() {
        return Err("官方 CLI 暂未返回可显示的百分比额度".into());
    }
    Ok(normalized)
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
            return Ok(UsageOutput { status: exit, stdout: out.clone(), stderr: err.clone() });
        }
        if Instant::now() >= deadline {
            let _ = child.kill(); let _ = child.wait();
            return Err("官方 CLI 查询超时".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn parse_usage(output: UsageOutput) -> Result<Vec<Value>, String> {
    if !output.status.success() {
        return Err("官方 CLI 查询失败，请检查 agy 登录状态".into());
    }
    parse_groups(&output.stdout)
}

pub fn query(workdir: &Path) -> Result<Vec<Value>, String> {
    parse_usage(run_usage(cli_command(workdir)?)?)
}

fn storage_log_marker(profile: &Path) -> Option<String> {
    let mut file = std::fs::File::open(cli_data_dir(profile).join("cli.log")).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(OUTPUT_LIMIT as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(OUTPUT_LIMIT as u64).read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail).lines().rev()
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

pub fn query_profile(profile: &Path) -> Result<Vec<Value>, String> {
    let executable = locate_cli().ok_or_else(|| "未找到官方 agy.exe".to_string())?;
    let output = run_profile_usage(&executable, profile)?;
    if !output.status.success() && sign_in_required(&output) {
        return Err("此账号的独立登录需要更新，请从账号菜单重新授权额度查询".into());
    }
    parse_usage(output)
}

#[derive(serde::Deserialize)]
struct ProfileIdentity {
    id_token_email: String,
}

pub fn profile_email(profile: &Path) -> Option<String> {
    // Read the address for attribution only. OAuth tokens stay in the
    // credential store created and updated by the official CLI.
    let folder = cli_data_dir(profile);
    let mut identities = ["antigravity-oauth-token", "jetski-standalone-oauth-token"].into_iter()
        .filter_map(|name| std::fs::File::open(folder.join(name)).ok())
        .map(|file| serde_json::from_reader::<_, ProfileIdentity>(file.take(OUTPUT_LIMIT as u64)).ok());
    let email = identities.next()??.id_token_email.trim().to_owned();
    let agrees = identities.all(|identity| identity.is_some_and(|identity|
        identity.id_token_email.trim().eq_ignore_ascii_case(&email)));
    (!email.is_empty() && agrees).then_some(email)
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
    fn normalizes_official_fixture_and_preserves_unknown_windows() {
        let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.35,"reset_time":"2026-12-11T12:00:00Z"},{"window":"5h","remaining_fraction":1},{"window":"daily","remaining_fraction":0},{"window":"monthly"}]}]}}});
        let groups = parse_groups(&serde_json::to_vec(&fixture).unwrap()).unwrap();
        assert_eq!(groups[0]["buckets"], json!([{"window":"week","pct":35.0,"reset":"2026-12-11T12:00:00Z"},{"window":"5h","pct":100.0},{"window":"daily","pct":0.0}]));
    }
    #[test]
    fn rejects_invalid_status_and_fraction() {
        assert!(parse_groups(br#"{"status":"ERROR"}"#).is_err());
        for fraction in [json!(-0.1), json!(1.1), json!("0.5"), Value::Null] {
            let fixture = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"x","buckets":[{"window":"weekly","remaining_fraction":fraction}]}]}}});
            assert!(parse_groups(&serde_json::to_vec(&fixture).unwrap()).is_err());
        }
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
