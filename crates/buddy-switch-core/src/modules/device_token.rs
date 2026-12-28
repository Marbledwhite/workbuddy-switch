//! `X-Device-Token`（Turing Shield SDK）设备令牌提供器。
//!
//! ## 为什么需要它（2026-12-28 社区定位 + 本机验证）
//!
//! CN 区上游对「非官方桌面客户端形态」的会话做了风控：先放行一次请求，随后把整条
//! 会话（含 refresh token 链）作废（表现为裸 401 HTML → 12153）。官方 5.13.2 的
//! 出站请求都带约 1.2–1.3KB 的 `X-Device-Token`（`v3:` 前缀），它由 WorkBuddy
//! 安装目录里的原生模块 `native/turing-sdk` 生成、约每 5 分钟刷新、**不出现在登录
//! 文件里**。本模块复用**本机已安装的官方客户端**（Electron 以 `ELECTRON_RUN_AS_NODE`
//! 运行只读 worker）加载该 SDK 取令牌，不伪造设备指纹、不持久化令牌。
//!
//! ## 约束
//!
//! - **令牌只留内存**：不写盘、不进日志（日志只打长度与 3 位前缀）。
//! - **失败降级**：找不到 SDK / 子进程失败 / 超时 ⇒ 不注入该头，其余请求照常。
//! - **5 分钟级缓存**：4 分钟主动刷新；失败指数退避（30s→300s），保留旧值直到过期。
//! - **仅 Windows** 能定位到 `WorkBuddy-app.exe` 与 `turing-sdk`；其它平台一律不可用。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::modules::config::now_ms;
use crate::modules::identity::valid_app_version;
use crate::modules::runtime_log;

/// 产品配置未声明 `turingSdk.channelId` 时的缺省通道号（官方 CN `product.json` 的值）。
pub const DEFAULT_CHANNEL_ID: i64 = 109144;

/// 覆盖 turing-sdk 位置的调试环境变量（与上游社区实现同名）。
pub const SDK_DIR_ENV: &str = "WORKBUDDY_TURING_SDK_DIR";

/// 后台刷新间隔：官方约 5 分钟刷新一次，这里留 1 分钟余量。
pub const REFRESH_INTERVAL_MS: i64 = 4 * 60 * 1000;

/// 缓存令牌超过该年龄即视为不可用（刷新长期失败时不再注入陈旧令牌）。
const TOKEN_STALE_MS: i64 = 15 * 60 * 1000;

/// 单次取令牌子进程的硬超时。
const FETCH_TIMEOUT_MS: u64 = 12_000;

const MAX_TOKEN_LEN: usize = 16 * 1024;
const WORKER_FILE_NAME: &str = "turing-device-worker.cjs";
const DEFAULT_PRODUCT_NAME: &str = "WorkBuddy";
const DEFAULT_PRODUCT_VERSION: &str = "5.13.2";

/// 在窗口态 Windows 上隐藏子进程控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 发现到的本机 Turing SDK 元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkMeta {
    /// `native/turing-sdk` 目录。
    pub dir: PathBuf,
    /// 用作 Node 运行时的 WorkBuddy 可执行体。
    pub exe: PathBuf,
    /// `turing-sdk-variant.json` 里的 `variant`（空串 = 未声明）。
    pub variant: String,
    /// Turing 通道号（来自产品配置 `config.turingSdk.channelId`）。
    pub channel_id: i64,
    /// 产品名（官方 `WorkBuddy`）。
    pub product_name: String,
    /// 桌面端版本（官方 5.13.2）。
    pub product_version: String,
}

#[derive(Default)]
struct State {
    started: bool,
    token: Option<String>,
    fetched_at_ms: i64,
    last_error: String,
    failures: u32,
    next_attempt_at: i64,
    sdk: Option<SdkMeta>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn lock_state() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 启动后台刷新线程（幂等）。首次调用立即尝试取一次令牌。
///
/// 这是纯内存/子进程状态，不依赖 Tokio 运行时，因此桌面端与 server 都可直接调用。
pub fn ensure_started() {
    let mut guard = lock_state();
    if guard.started {
        return;
    }
    guard.started = true;
    drop(guard);
    let spawned = std::thread::Builder::new()
        .name("device-token".to_string())
        .spawn(worker_loop);
    if let Err(error) = spawned {
        let mut guard = lock_state();
        guard.started = false;
        guard.last_error = format!("无法启动设备令牌线程: {error}");
    }
}

fn worker_loop() {
    loop {
        let wait_ms = refresh_step();
        std::thread::sleep(Duration::from_millis(wait_ms.clamp(50, 60_000) as u64));
    }
}

/// 执行一轮刷新并返回下一次醒来的等待时长（毫秒）。
fn refresh_step() -> i64 {
    let now = now_ms();
    {
        let guard = lock_state();
        if guard.token.is_some() && now.saturating_sub(guard.fetched_at_ms) < REFRESH_INTERVAL_MS {
            return REFRESH_INTERVAL_MS - now.saturating_sub(guard.fetched_at_ms);
        }
        if now < guard.next_attempt_at {
            return guard.next_attempt_at - now;
        }
    }
    match fetch_token() {
        Ok((token, meta)) => {
            runtime_log::info(
                "device-token",
                format!(
                    "设备令牌已就绪 len={} prefix={} sdk={} variant={} product={} channel={}",
                    token.len(),
                    token_prefix(&token),
                    meta.dir.display(),
                    if meta.variant.is_empty() { "-" } else { &meta.variant },
                    meta.product_version,
                    meta.channel_id,
                ),
            );
            let mut guard = lock_state();
            guard.sdk = Some(meta);
            guard.token = Some(token);
            guard.fetched_at_ms = now_ms();
            guard.last_error.clear();
            guard.failures = 0;
            guard.next_attempt_at = 0;
            REFRESH_INTERVAL_MS
        }
        Err(error) => {
            let mut guard = lock_state();
            guard.failures = guard.failures.saturating_add(1);
            let delay = backoff_ms(guard.failures);
            guard.next_attempt_at = now_ms().saturating_add(delay);
            let message = truncate(&error, 200);
            if guard.last_error != message || guard.failures == 1 || guard.failures % 10 == 0 {
                runtime_log::warn(
                    "device-token",
                    format!("设备令牌不可用（第 {} 次尝试）：{message}", guard.failures),
                );
            }
            guard.last_error = message;
            delay
        }
    }
}

/// 失败退避：30s × 2^(failures-1)，封顶 300s。
fn backoff_ms(failures: u32) -> i64 {
    let shift = failures.saturating_sub(1).min(4);
    (30_000i64 << shift).min(300_000)
}

/// 取当前可用的设备令牌（同步、非阻塞）。未就绪 / 过期 / 未启动时返回 `None`。
pub fn peek() -> Option<String> {
    let guard = lock_state();
    let token = guard.token.as_ref()?;
    if now_ms().saturating_sub(guard.fetched_at_ms) > TOKEN_STALE_MS {
        return None;
    }
    Some(token.clone())
}

/// 诊断状态（不含令牌原文）。
pub fn status() -> Value {
    let guard = lock_state();
    let available = guard.token.is_some()
        && now_ms().saturating_sub(guard.fetched_at_ms) <= TOKEN_STALE_MS;
    json!({
        "enabled": true,
        "started": guard.started,
        "available": available,
        "tokenLength": guard.token.as_ref().map(|t| t.len()).unwrap_or(0),
        "tokenPrefix": guard.token.as_deref().map(token_prefix).unwrap_or_default(),
        "fetchedAt": if guard.fetched_at_ms > 0 { json!(guard.fetched_at_ms) } else { Value::Null },
        "failures": guard.failures,
        "lastError": if guard.last_error.is_empty() { Value::Null } else { json!(guard.last_error) },
        "refreshIntervalMs": REFRESH_INTERVAL_MS,
        "sdk": guard.sdk.as_ref().map(|meta| json!({
            "dir": meta.dir.to_string_lossy(),
            "exe": meta.exe.to_string_lossy(),
            "variant": meta.variant,
            "channelId": meta.channel_id,
            "productName": meta.product_name,
            "productVersion": meta.product_version,
        })),
    })
}

/// 只输出令牌前 3 位（`v3:`）用于日志辨识，绝不打印完整令牌。
fn token_prefix(token: &str) -> String {
    token.chars().take(3).collect()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max_chars).collect::<String>() + "…"
    }
}

/// 取一次令牌（发现 SDK → 写 worker → 子进程 → 解析）。
fn fetch_token() -> Result<(String, SdkMeta), String> {
    let meta = discover_sdk()?;
    let worker = crate::modules::config::store_dir().join(WORKER_FILE_NAME);
    write_worker_script(&worker)?;
    let stdout = run_worker(&meta, &worker, FETCH_TIMEOUT_MS)?;
    let token = parse_worker_output(&stdout)?;
    Ok((token, meta))
}

fn write_worker_script(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 worker 目录失败: {e}"))?;
    }
    crate::modules::config::atomic_write(path, WORKER_SCRIPT)
        .map_err(|e| format!("写入设备令牌 worker 失败: {e}"))
}

/// 启动子进程：用 WorkBuddy 自带 Electron 以 Node 模式加载 turing-sdk。
fn run_worker(meta: &SdkMeta, worker: &Path, timeout_ms: u64) -> Result<String, String> {
    let mut command = Command::new(&meta.exe);
    command
        .arg(worker)
        .arg("token")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("NODE_OPTIONS")
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env("TURING_SDK_DIR", &meta.dir)
        .env(
            "TURING_TIMEOUT_MS",
            timeout_ms.saturating_sub(2000).max(1000).to_string(),
        )
        .env("TURING_CHANNEL_ID", meta.channel_id.to_string())
        .env("TURING_PRODUCT_NAME", &meta.product_name)
        .env("TURING_PRODUCT_VERSION", &meta.product_version)
        .env("TURING_KEYCHAIN_STORAGE", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动设备令牌子进程失败: {error}"))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if started.elapsed() >= Duration::from_millis(timeout_ms) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("设备令牌子进程超时（{timeout_ms}ms）"));
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待设备令牌子进程失败: {error}"));
            }
        }
    }
    let mut stdout = String::new();
    if let Some(pipe) = stdout_pipe.take() {
        let _ = pipe.take(64 * 1024).read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(pipe) = stderr_pipe.take() {
        let _ = pipe.take(4096).read_to_string(&mut stderr);
    }
    if stdout.trim().is_empty() {
        return Err(format!(
            "设备令牌子进程无输出（stderr: {}）",
            truncate(stderr.trim(), 160)
        ));
    }
    Ok(stdout)
}

/// 解析 worker 的单行 JSON 输出（取最后一行非空）。
fn parse_worker_output(stdout: &str) -> Result<String, String> {
    let line = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "设备令牌子进程输出为空".to_string())?;
    let document: Value =
        serde_json::from_str(line).map_err(|_| "设备令牌子进程输出不是 JSON".to_string())?;
    if document.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = document
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let message = document
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(format!("设备令牌获取失败（{reason}）：{}", truncate(message, 160)));
    }
    let token = document
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| "设备令牌输出缺少 token 字段".to_string())?;
    validate_token(token)
}

/// 校验令牌形态：非空、无空白/控制字符、长度受限。不限制前缀（SDK 版本可能演进）。
fn validate_token(raw: &str) -> Result<String, String> {
    let token = raw.trim();
    if token.is_empty() {
        return Err("设备令牌为空".to_string());
    }
    if token.len() > MAX_TOKEN_LEN {
        return Err(format!("设备令牌过长（{} 字节）", token.len()));
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("设备令牌含空白或控制字符".to_string());
    }
    if token.len() < 8 {
        return Err("设备令牌过短".to_string());
    }
    Ok(token.to_string())
}

/// 发现本机 WorkBuddy 的 Turing SDK 及其运行时可执行体。
pub fn discover_sdk() -> Result<SdkMeta, String> {
    if let Ok(dir) = std::env::var(SDK_DIR_ENV) {
        let raw = dir.trim();
        if !raw.is_empty() {
            let path = PathBuf::from(raw);
            let sdk_dir = if is_sdk_dir(&path) {
                path
            } else {
                path.join("resources")
                    .join("app.asar.unpacked")
                    .join("native")
                    .join("turing-sdk")
            };
            let exe = exe_for_sdk_dir(&sdk_dir).ok_or_else(|| {
                format!(
                    "WORKBUDDY_TURING_SDK_DIR 指向 {}，但未找到 WorkBuddy 可执行体",
                    sdk_dir.display()
                )
            })?;
            return meta_from_sdk_dir(&sdk_dir, &exe);
        }
    }
    let candidates = exe_candidates();
    if candidates.is_empty() {
        return Err(
            "未在本机找到 WorkBuddy 桌面端的 Turing SDK（native/turing-sdk）".to_string(),
        );
    }
    let mut last_error = String::new();
    for exe in candidates {
        match meta_from_exe(&exe) {
            Ok(meta) => return Ok(meta),
            Err(error) => last_error = error,
        }
    }
    Err(if last_error.is_empty() {
        "未在本机找到 WorkBuddy 桌面端的 Turing SDK（native/turing-sdk）".to_string()
    } else {
        last_error
    })
}

/// 候选可执行体（按优先级）：显式环境变量 → 版本化运行中主程序 → 启动器 →
/// 启动器同级 `versions/*/WorkBuddy-app.exe`（按版本号降序）。
///
/// ⚠️ 启动器 `WorkBuddy.exe` 所在目录**没有** `resources/`；SDK 在
/// `versions/<ver>/resources/app.asar.unpacked/native/turing-sdk`，因此必须先试
/// 版本化主程序，再退回启动器（供非常规安装布局兜底）。
fn exe_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if path.is_file() && !out.iter().any(|existing| existing == &path) {
            out.push(path);
        }
    };
    if let Ok(raw) = std::env::var("WORKBUDDY_APP_EXECUTABLE") {
        let path = PathBuf::from(raw.trim());
        if path.is_file() {
            push(path);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use crate::modules::region::Region;
        if let Some(probe) = crate::modules::process::windows_workbuddy_probe_exe_path_for(Region::Cn) {
            push(probe);
        }
        if let Some(launcher) = crate::modules::process::windows_workbuddy_exe_path_for(Region::Cn) {
            if let Some(root) = launcher.parent() {
                let mut versioned: Vec<(String, PathBuf)> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(root.join("versions")) {
                    for entry in entries.flatten() {
                        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            continue;
                        }
                        let candidate = entry.path().join("WorkBuddy-app.exe");
                        if !candidate.is_file() {
                            continue;
                        }
                        let name = entry.file_name().to_string_lossy().to_string();
                        versioned.push((name, candidate));
                    }
                }
                versioned.sort_by(|a, b| version_sort_key(a).cmp(&version_sort_key(b)));
                versioned.reverse();
                for (_, candidate) in versioned {
                    push(candidate);
                }
            }
            push(launcher);
        }
    }
    out
}

/// 版本目录名排序键（`5.13.2` → `(5, 13, 2)`；非数字段按 0）。
fn version_sort_key(entry: &(String, PathBuf)) -> (u64, u64, u64, String) {
    let name = &entry.0;
    let mut parts = name.split(|c: char| !c.is_ascii_digit());
    let mut next = || parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    (next(), next(), next(), name.clone())
}

fn is_sdk_dir(dir: &Path) -> bool {
    dir.join("index.cjs").is_file()
        && dir
            .join("build")
            .join("Release")
            .join("turing_sdk.node")
            .is_file()
}

/// 从 SDK 目录向上找可执行体（`<version>\WorkBuddy-app.exe` 等）。
fn exe_for_sdk_dir(sdk_dir: &Path) -> Option<PathBuf> {
    const NAMES: &[&str] = &["WorkBuddy-app.exe", "WorkBuddy.exe", "WorkBuddyAI-app.exe"];
    for ancestor in sdk_dir.ancestors().take(8) {
        for name in NAMES {
            let candidate = ancestor.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 由可执行体路径推出 SDK 目录并读取元数据。
fn meta_from_exe(exe: &Path) -> Result<SdkMeta, String> {
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "WorkBuddy 可执行体路径无父目录".to_string())?;
    let sdk_dir = exe_dir
        .join("resources")
        .join("app.asar.unpacked")
        .join("native")
        .join("turing-sdk");
    meta_from_sdk_dir(&sdk_dir, exe)
}

/// 校验目录并读取 variant / 产品配置。
fn meta_from_sdk_dir(sdk_dir: &Path, exe: &Path) -> Result<SdkMeta, String> {
    if !is_sdk_dir(sdk_dir) {
        return Err(format!(
            "Turing SDK 目录不完整（缺 index.cjs 或 build/Release/turing_sdk.node）：{}",
            sdk_dir.display()
        ));
    }
    let variant = std::fs::read_to_string(
        sdk_dir
            .join("build")
            .join("Release")
            .join("turing-sdk-variant.json"),
    )
    .ok()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|value| value.get("variant").and_then(Value::as_str).map(str::to_string))
    .unwrap_or_default();
    if !variant.is_empty() && variant != "domestic" {
        return Err(format!(
            "Turing SDK 变体不匹配（variant={variant}，期望 domestic）"
        ));
    }
    let (channel_id, product_name, version_from_config) = read_product_config(exe);
    let version_from_dir = exe
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| valid_app_version(name))
        .map(str::to_string);
    let product_version = version_from_config
        .or(version_from_dir)
        .unwrap_or_else(|| DEFAULT_PRODUCT_VERSION.to_string());
    Ok(SdkMeta {
        dir: sdk_dir.to_path_buf(),
        exe: exe.to_path_buf(),
        variant,
        channel_id,
        product_name,
        product_version,
    })
}

/// 从安装目录的 `cli/product.json` 读取通道号 / 产品名 / 版本（失败用缺省值）。
fn read_product_config(exe: &Path) -> (i64, String, Option<String>) {
    let product_file = exe
        .parent()
        .map(|dir| {
            dir.join("resources")
                .join("app.asar.unpacked")
                .join("cli")
                .join("product.json")
        });
    let parsed = product_file
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(document) = parsed else {
        return (DEFAULT_CHANNEL_ID, DEFAULT_PRODUCT_NAME.to_string(), None);
    };
    let channel_id = document
        .pointer("/config/turingSdk/channelId")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0 && *value <= i32::MAX as i64)
        .unwrap_or(DEFAULT_CHANNEL_ID);
    let product_name = document
        .get("productName")
        .or_else(|| document.get("applicationName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_PRODUCT_NAME)
        .to_string();
    let version = document
        .get("genieVersion")
        .or_else(|| document.get("productVersion"))
        .and_then(Value::as_str)
        .filter(|value| valid_app_version(value))
        .map(str::to_string);
    (channel_id, product_name, version)
}

/// worker 脚本：只读加载本机 turing-sdk，stdout 输出一行 JSON（令牌只走 stdout）。
const WORKER_SCRIPT: &str = r#"'use strict';
const sdkDir = String(process.env.TURING_SDK_DIR || '').trim();
const timeoutMs = Number.parseInt(process.env.TURING_TIMEOUT_MS || '', 10) || 10000;
let finished = false;
function finish(code, payload) {
  if (finished) return;
  finished = true;
  process.stdout.write(JSON.stringify(payload) + '\n', function () { process.exit(code); });
}
function main() {
  if (!sdkDir) { finish(1, { ok: false, reason: 'no-dir', message: 'TURING_SDK_DIR is not set' }); return; }
  let sdk;
  try { sdk = require(sdkDir); }
  catch (e) { finish(1, { ok: false, reason: 'load-failed', message: String((e && e.message) || e).slice(0, 300) }); return; }
  let supported = true;
  try { if (typeof sdk.isSupported === 'function') supported = sdk.isSupported() === true; }
  catch (e) { supported = false; }
  if (!supported) {
    let detail = 'unsupported platform';
    try { if (typeof sdk.getLoadError === 'function' && sdk.getLoadError()) detail = String(sdk.getLoadError()); } catch (e) {}
    finish(1, { ok: false, reason: 'unsupported', message: detail.slice(0, 300) });
    return;
  }
  const channelId = Number.parseInt(process.env.TURING_CHANNEL_ID || '109144', 10);
  const productName = process.env.TURING_PRODUCT_NAME || 'WorkBuddy';
  const productVersion = process.env.TURING_PRODUCT_VERSION || '5.13.2';
  const startedAt = Date.now();
  try { sdk.configure(channelId, productName, productVersion, false); }
  catch (e) { finish(2, { ok: false, reason: 'configure-failed', message: String((e && e.message) || e).slice(0, 300) }); return; }
  Promise.resolve()
    .then(function () {
      return sdk.fetchDeviceToken({
        usingCachedMessage: true,
        includesOutdatedMessage: true,
        includesDeviceInfo: true,
        timeoutMs: Math.max(1000, timeoutMs - 2000)
      });
    })
    .then(function (value) {
      const token = String(value == null ? '' : value).trim();
      if (!token) { finish(2, { ok: false, reason: 'empty', message: 'sdk returned an empty token', ms: Date.now() - startedAt }); return; }
      finish(0, { ok: true, token: token, ms: Date.now() - startedAt });
    })
    .catch(function (error) {
      finish(2, { ok: false, reason: 'fetch-failed', message: String((error && error.message) || error).slice(0, 300), ms: Date.now() - startedAt });
    });
}
main();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sdk_fixture() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "bs-turing-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let version_dir = root.join("versions").join("5.13.2");
        let resources = version_dir.join("resources").join("app.asar.unpacked");
        let sdk_dir = resources.join("native").join("turing-sdk");
        std::fs::create_dir_all(sdk_dir.join("build").join("Release")).unwrap();
        std::fs::create_dir_all(resources.join("cli")).unwrap();
        std::fs::write(sdk_dir.join("index.cjs"), "module.exports = {};").unwrap();
        std::fs::write(
            sdk_dir.join("build").join("Release").join("turing_sdk.node"),
            b"fake",
        )
        .unwrap();
        std::fs::write(
            sdk_dir
                .join("build")
                .join("Release")
                .join("turing-sdk-variant.json"),
            r#"{"variant":"domestic"}"#,
        )
        .unwrap();
        std::fs::write(
            resources.join("cli").join("product.json"),
            r#"{"productName":"WorkBuddy","genieVersion":"5.13.2","config":{"turingSdk":{"channelId":109144}}}"#,
        )
        .unwrap();
        let exe = version_dir.join("WorkBuddy-app.exe");
        std::fs::write(&exe, b"fake-exe").unwrap();
        (root, version_dir)
    }

    #[test]
    fn parses_ok_and_error_worker_output() {
        let token = "v3:".to_string() + &"a".repeat(1200);
        let line = json!({"ok": true, "token": token, "ms": 12}).to_string();
        assert_eq!(parse_worker_output(&line).unwrap(), token);

        let noise = format!("warning: noise line\n{line}\n");
        assert_eq!(parse_worker_output(&noise).unwrap(), token);

        let error = json!({"ok": false, "reason": "fetch-failed", "message": "boom"}).to_string();
        let err = parse_worker_output(&error).unwrap_err();
        assert!(err.contains("fetch-failed") && err.contains("boom"), "{err}");
        assert!(parse_worker_output("not json").is_err());
        assert!(parse_worker_output("").is_err());
    }

    #[test]
    fn token_validation_rejects_blank_control_and_oversize() {
        assert_eq!(validate_token("  v3:abc-123_XYZ  ").unwrap(), "v3:abc-123_XYZ");
        assert!(validate_token("").is_err());
        assert!(validate_token("short").is_err());
        assert!(validate_token("v3:abc def ghi").is_err());
        assert!(validate_token("v3:abc\nxyz").is_err());
        assert!(validate_token(&"a".repeat(MAX_TOKEN_LEN + 1)).is_err());
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff_ms(1), 30_000);
        assert_eq!(backoff_ms(2), 60_000);
        assert_eq!(backoff_ms(3), 120_000);
        assert_eq!(backoff_ms(4), 240_000);
        assert_eq!(backoff_ms(5), 300_000);
        assert_eq!(backoff_ms(99), 300_000);
    }

    #[test]
    fn discovers_sdk_from_versioned_install_layout() {
        let (root, version_dir) = temp_sdk_fixture();
        let exe = version_dir.join("WorkBuddy-app.exe");
        let meta = meta_from_exe(&exe).expect("应能从 versions 布局发现 SDK");
        assert_eq!(meta.dir, version_dir.join("resources").join("app.asar.unpacked").join("native").join("turing-sdk"));
        assert_eq!(meta.variant, "domestic");
        assert_eq!(meta.channel_id, 109144);
        assert_eq!(meta.product_name, "WorkBuddy");
        assert_eq!(meta.product_version, "5.13.2");
        assert_eq!(meta.exe, exe);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_overseas_variant_and_incomplete_dirs() {
        let (root, version_dir) = temp_sdk_fixture();
        let sdk_dir = version_dir
            .join("resources")
            .join("app.asar.unpacked")
            .join("native")
            .join("turing-sdk");
        let exe = version_dir.join("WorkBuddy-app.exe");
        std::fs::write(
            sdk_dir
                .join("build")
                .join("Release")
                .join("turing-sdk-variant.json"),
            r#"{"variant":"overseas"}"#,
        )
        .unwrap();
        let err = meta_from_sdk_dir(&sdk_dir, &exe).unwrap_err();
        assert!(err.contains("变体不匹配"), "{err}");

        std::fs::remove_dir_all(root.join("versions").join("5.13.2").join("resources").join("app.asar.unpacked").join("native").join("turing-sdk").join("build")).unwrap();
        assert!(meta_from_exe(&exe).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn product_config_falls_back_when_missing_or_dirty() {
        let root = std::env::temp_dir().join(format!(
            "bs-turing-cfg-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let version_dir = root.join("versions").join("9.9.9");
        std::fs::create_dir_all(&version_dir).unwrap();
        let exe = version_dir.join("WorkBuddy-app.exe");
        std::fs::write(&exe, b"x").unwrap();
        assert_eq!(
            read_product_config(&exe),
            (DEFAULT_CHANNEL_ID, DEFAULT_PRODUCT_NAME.to_string(), None)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
