//! `sessions/report` + `sessions/heartbeat` 会话保活（CN）。
//!
//! ## 为什么
//!
//! 官方 WorkBuddy 5.13.2 登录后先发一次 `POST /v2/plugin/auth/sessions/report`（设备身份
//! 上报），随后约每小时发一次 `POST /v2/plugin/auth/sessions/heartbeat`（`SessionPresenceService`），
//! 间隔由响应里的 `next_heartbeat_seconds` 动态决定；心跳只维持「会话存在感」，不轮换任何
//! 凭据（见上游 issue #361 的抓包分析）。
//!
//! 本模块按相同形态补齐这条链路，使保活不再依赖「无条件 refresh」（issue #361 建议），
//! 降低 refresh token 轮换次数与被判重用（12153）的风险。
//!
//! ## 约束
//!
//! - 仅 CN；且仅对「未被桌面端独占」的活跃账号（`desktop_guard::load_active_accounts_for`）。
//! - 心跳/上报失败只做退避并记本地状态，不改账号库凭据；**唯一例外**：同一账号此前
//!   心跳成功过、本地 `access_token` 尚未过期，且连续两次心跳被 401 拒绝 ⇒ 认定服务端
//!   会话已失效，落 `needs_relogin` + `session_revoked_at`（与网关裸 401 的单号隔离
//!   同口径）。404/501、本地已过期的 token、从未成功过的端点都不触发该判定。
//! - 404 / 501 视为端点未上线，退避 30 分钟；其余失败 30s→300s 指数退避。
//! - 状态文件 `~/.buddy-switch/session_presence.json`（仅时间/失败数/上报指纹，**不含令牌**）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::modules::account;
use crate::modules::config::{atomic_write, now_ms, store_dir};
use crate::modules::desktop_guard;
use crate::modules::device_token;
use crate::modules::identity;
use crate::modules::region::{Region, CN_WORKBUDDY_API_BASE};
use crate::modules::runtime_log;

/// 心跳默认间隔（响应缺失 / 非法时的兜底）。
pub const DEFAULT_HEARTBEAT_SECONDS: i64 = 30;
/// 心跳间隔下限（秒）。
pub const MIN_HEARTBEAT_SECONDS: i64 = 10;
/// 心跳间隔上限（秒）：官方正常约每小时一次。
pub const MAX_HEARTBEAT_SECONDS: i64 = 3600;
const FAILURE_BASE_MS: i64 = 30_000;
const FAILURE_MAX_MS: i64 = 300_000;
const NOT_IMPLEMENTED_BACKOFF_MS: i64 = 1_800_000;
const STATE_FILE_NAME: &str = "session_presence.json";
const HEARTBEAT_PATH: &str = "/v2/plugin/auth/sessions/heartbeat";
const REPORT_PATH: &str = "/v2/plugin/auth/sessions/report";
/// 心跳新鲜窗口：2 小时内成功过即可视为「会话有存在感」，供保活判断跳过无条件 refresh。
pub const FRESH_HEARTBEAT_WINDOW_MS: i64 = 2 * 3600 * 1000;

/// 单个账号的会话保活状态（持久化）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct PresenceEntry {
    /// 最近一次成功 `report` 的指纹（`deviceId\x1fdeviceName\x1fuid\x1fenterpriseId`）。
    reported_fingerprint: String,
    /// 下一次心跳时刻（epoch ms；0 = 立即）。
    next_heartbeat_at_ms: i64,
    /// 最近一次心跳成功时刻（epoch ms）。
    last_heartbeat_ok_ms: i64,
    /// 最近一次心跳尝试时刻（epoch ms）。
    last_attempt_ms: i64,
    /// 连续失败次数。
    failures: u32,
    /// 最近一次错误（截断；不含令牌）。
    last_error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct PresenceFile {
    version: u32,
    accounts: BTreeMap<String, PresenceEntry>,
}

impl Default for PresenceFile {
    fn default() -> Self {
        Self {
            version: 1,
            accounts: BTreeMap::new(),
        }
    }
}

fn state_path() -> PathBuf {
    store_dir().join(STATE_FILE_NAME)
}

fn load_from(path: &Path) -> PresenceFile {
    let mut file: PresenceFile = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if file.version == 0 {
        file.version = 1;
    }
    file
}

fn save_to(path: &Path, file: &PresenceFile) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(file) {
        Ok(content) => atomic_write(path, &content).is_ok(),
        Err(_) => false,
    }
}

/// 某 uid 是否在 `max_age_ms` 内成功心跳过（供保活跳过无条件 refresh）。
pub fn heartbeat_fresh_for(uid: &str, now: i64, max_age_ms: i64) -> bool {
    if uid.is_empty() {
        return false;
    }
    let file = load_from(&state_path());
    let Some(entry) = file.accounts.get(&presence_key(uid)) else {
        return false;
    };
    entry.last_heartbeat_ok_ms > 0 && now.saturating_sub(entry.last_heartbeat_ok_ms) <= max_age_ms
}

fn presence_key(uid: &str) -> String {
    format!("cn:{uid}")
}

/// 首次（或重新上报后）心跳的**账号间初始相位**：0–45 秒，按 uid 稳定散开。
///
/// 借鉴 panel / hub 的后台任务错峰：多个账号首次上报后若都从 `next=0` 起步，会在
/// 同一个 30 秒周期里排成一串连续心跳；给每个 uid 一个固定相位后，心跳时刻自然错开，
/// 不再出现「同机同出口多号同一分钟齐发」这种可关联模式。
fn initial_heartbeat_delay_ms(uid: &str) -> i64 {
    // FNV-1a 64-bit：稳定、无需随机数状态，同一 uid 每次结果一致。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in uid.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % 45_000) as i64
}

/// 解析 `next_heartbeat_seconds`（顶层或 `data.*`；夹到 10–3600，缺失/非法用 30）。
pub fn parse_next_heartbeat_seconds(document: &Value) -> i64 {
    let raw = document
        .get("next_heartbeat_seconds")
        .and_then(Value::as_i64)
        .or_else(|| {
            document
                .pointer("/data/next_heartbeat_seconds")
                .and_then(Value::as_i64)
        });
    match raw {
        Some(value) if value > 0 => value.clamp(MIN_HEARTBEAT_SECONDS, MAX_HEARTBEAT_SECONDS),
        _ => DEFAULT_HEARTBEAT_SECONDS,
    }
}

/// 失败退避：404/501 固定 30 分钟；其余 `min(300s, 30s × 2^(failures-1))`。
pub fn failure_backoff_ms(failures: u32, status: u16) -> i64 {
    if status == 404 || status == 501 {
        return NOT_IMPLEMENTED_BACKOFF_MS;
    }
    let shift = failures.saturating_sub(1).min(4);
    (FAILURE_BASE_MS << shift).min(FAILURE_MAX_MS)
}

/// 一次心跳 401 是否足以把账号标成「会话已失效」。
///
/// 边界刻意收得很紧：账号必须**此前成功心跳过**（证明该端点对这枚令牌本来是通的）、
/// 本地 `access_token` 仍未过期（排除「只是等刷新」）、token 是明文，且**连续两次**
/// 401（排除单次抖动）。任一不满足都只记录失败与退避，不写账号库。
fn heartbeat_rejection_proves_session_revoked(
    account: &Value,
    status: u16,
    failures: u32,
    last_heartbeat_ok_ms: i64,
    now_ms: i64,
) -> bool {
    if status != 401 || failures < 2 || last_heartbeat_ok_ms <= 0 {
        return false;
    }
    let has_plain_token = account::get_str(account, "access_token")
        .map(|token| !token.trim().is_empty())
        .unwrap_or(false);
    if !has_plain_token {
        return false;
    }
    account
        .get("expiresAt")
        .and_then(Value::as_i64)
        .is_some_and(|expires_at| expires_at > now_ms)
}

/// 32 位十六进制请求 ID。
fn request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 设备 ID：优先复用官方客户端配置目录的 `device-id`（同一台机器的官方身份），
/// 缺失/非法时在 BS 存储目录生成并持久化一个 UUID。
fn resolve_device_id() -> String {
    let official = crate::modules::config::home_dir()
        .join(".workbuddy")
        .join("device-id");
    if let Some(id) = read_valid_device_id(&official) {
        return id;
    }
    let own = store_dir().join("device-id");
    if let Some(id) = read_valid_device_id(&own) {
        return id;
    }
    let generated = uuid::Uuid::new_v4().to_string();
    if let Some(parent) = own.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = atomic_write(&own, &generated);
    generated
}

fn read_valid_device_id(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let id = raw.trim().to_ascii_lowercase();
    is_valid_device_id(&id).then_some(id)
}

fn is_valid_device_id(value: &str) -> bool {
    let len = value.len();
    (8..=64).contains(&len)
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 与 JS `encodeURIComponent` 等价的最小实现（用于 `x-device-name`）。
fn encode_uri_component(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.as_bytes() {
        let b = *byte;
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn device_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-device".to_string());
    let trimmed = raw.trim().trim_end_matches(".local");
    let base = if trimmed.is_empty() {
        "unknown-device"
    } else {
        trimmed
    };
    let truncated: String = base.chars().take(64).collect();
    encode_uri_component(&truncated)
}

/// 心跳共用的基础头（拿到设备令牌时另加 `X-Device-Token`）。
pub fn presence_headers(
    account: &Value,
    device_token: Option<&str>,
    request_id: &str,
) -> std::collections::HashMap<String, String> {
    let mut headers = std::collections::HashMap::new();
    headers.insert(
        "Accept".to_string(),
        "application/json, text/plain, */*".to_string(),
    );
    headers.insert(
        "Content-Type".to_string(),
        "application/x-www-form-urlencoded".to_string(),
    );
    headers.insert(
        "Authorization".to_string(),
        format!(
            "Bearer {}",
            account::get_str(account, "access_token").unwrap_or_default()
        ),
    );
    headers.insert("User-Agent".to_string(), "axios/1.16.1".to_string());
    headers.insert("X-Client-Platform".to_string(), "windows".to_string());
    headers.insert("X-Client-Product".to_string(), "WorkBuddy".to_string());
    let client_version = identity::resolve_chat_identity(Region::Cn).client_version;
    headers.insert("X-Client-Version".to_string(), client_version);
    headers.insert("X-Domain".to_string(), "www.workbuddy.cn".to_string());
    headers.insert("X-Request-Id".to_string(), request_id.to_string());
    if let Some(token) = device_token.map(str::trim).filter(|token| !token.is_empty()) {
        headers.insert("X-Device-Token".to_string(), token.to_string());
    }
    headers
}

/// `report` 额外携带的设备身份三头。
pub fn report_headers(
    account: &Value,
    device_token: Option<&str>,
    request_id: &str,
    device_id: &str,
    device_name_encoded: &str,
) -> std::collections::HashMap<String, String> {
    let mut headers = presence_headers(account, device_token, request_id);
    headers.insert("X-Device-Id".to_string(), device_id.to_string());
    headers.insert("X-Channel-Device-Id".to_string(), device_id.to_string());
    headers.insert(
        "X-Device-Name".to_string(),
        device_name_encoded.to_string(),
    );
    headers
}

/// 上报指纹：`deviceId \x1f deviceName \x1f uid \x1f enterpriseId`。
pub fn report_fingerprint(
    device_id: &str,
    device_name_encoded: &str,
    uid: &str,
    enterprise_id: &str,
) -> String {
    format!("{device_id}\x1f{device_name_encoded}\x1f{uid}\x1f{enterprise_id}")
}

fn presence_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .expect("failed to build presence http client")
    })
}

struct PresenceHttpError {
    status: u16,
    message: String,
}

async fn post_presence(
    path: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Result<(u16, Value, String), PresenceHttpError> {
    let url = format!("{CN_WORKBUDDY_API_BASE}{path}");
    let mut request = presence_client().post(&url).body("");
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| PresenceHttpError {
        status: 0,
        message: crate::modules::net::describe_transport_error(&error),
    })?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let document = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(PresenceHttpError {
            status,
            message: format!(
                "HTTP {status}: {}",
                text.chars().take(160).collect::<String>()
            ),
        });
    }
    Ok((status, document, text))
}

async fn send_report(
    account: &Value,
    device_token: Option<&str>,
    device_id: &str,
    device_name_encoded: &str,
) -> Result<(), PresenceHttpError> {
    let headers = report_headers(
        account,
        device_token,
        &request_id(),
        device_id,
        device_name_encoded,
    );
    let (_, document, _) = post_presence(REPORT_PATH, &headers).await?;
    let code = document.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(PresenceHttpError {
            status: 200,
            message: format!(
                "report code={code}: {}",
                document
                    .get("msg")
                    .or_else(|| document.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
        });
    }
    Ok(())
}

async fn send_heartbeat(
    account: &Value,
    device_token: Option<&str>,
) -> Result<i64, PresenceHttpError> {
    let headers = presence_headers(account, device_token, &request_id());
    let (_, document, _) = post_presence(HEARTBEAT_PATH, &headers).await?;
    Ok(parse_next_heartbeat_seconds(&document))
}

/// 当前参与保活的 CN 账号：活跃（未被桌面端独占）、未暂停、未吊销、有明文 access token。
fn active_accounts() -> Vec<Value> {
    desktop_guard::load_active_accounts_for(Region::Cn)
        .into_iter()
        .filter(|account| !account::automation_paused(account))
        .filter(|account| account.get("needs_relogin").and_then(Value::as_bool) != Some(true))
        .filter(|account| {
            account
                .get("account_restricted")
                .and_then(Value::as_bool)
                != Some(true)
        })
        .filter(|account| {
            account::get_str(account, "access_token")
                .map(|token| !token.trim().is_empty())
                .unwrap_or(false)
        })
        .filter(|account| {
            account::get_str(account, "uid")
                .map(|uid| !uid.trim().is_empty())
                .unwrap_or(false)
        })
        .collect()
}

fn short_uid(uid: &str) -> String {
    uid.chars().take(8).collect()
}

/// 执行一轮：对到期的活跃 CN 账号补发 `report`（每设备指纹一次）与 `heartbeat`。
///
/// 由后台任务每 60 秒调用；单个账号的内网/上游失败不影响其他账号。
pub async fn run_once() -> Value {
    device_token::ensure_started();
    let accounts = active_accounts();
    if accounts.is_empty() {
        return json!({"accounts": 0, "reported": 0, "heartbeats": 0});
    }
    let device_token = device_token::peek();
    if device_token.is_none() {
        // 设备令牌尚未就绪或不可用：本轮不发（避免用非官方形态撞上游），下轮再试。
        return json!({"accounts": accounts.len(), "skipped": "device_token_unavailable"});
    }
    let device_id = resolve_device_id();
    let device_name = device_name();
    let path = state_path();
    let mut file = load_from(&path);
    let mut dirty = false;
    let mut reported = 0usize;
    let mut heartbeats = 0usize;

    for account in accounts {
        let uid = account::get_str(&account, "uid").unwrap_or_default();
        if uid.is_empty() {
            continue;
        }
        let enterprise = account::get_str(&account, "enterpriseId")
            .or_else(|| account::get_str(&account, "enterprise_id"))
            .unwrap_or_default();
        let fingerprint = report_fingerprint(&device_id, &device_name, &uid, &enterprise);
        let key = presence_key(&uid);
        let entry = file.accounts.entry(key).or_default();

        if entry.reported_fingerprint != fingerprint {
            match send_report(&account, device_token.as_deref(), &device_id, &device_name).await {
                Ok(()) => {
                    entry.reported_fingerprint = fingerprint;
                    // 按 uid 错开首次心跳（0–45s 相位），避免多账号同一周期齐发。
                    entry.next_heartbeat_at_ms =
                        now_ms().saturating_add(initial_heartbeat_delay_ms(&uid));
                    entry.last_error.clear();
                    dirty = true;
                    reported += 1;
                    runtime_log::info(
                        "presence",
                        format!("会话设备上报成功 uid={} region=cn", short_uid(&uid)),
                    );
                }
                Err(error) => {
                    // 上报失败不阻塞心跳；下轮仍会重试上报。
                    entry.last_error = format!("report: {}", truncate(&error.message, 180));
                    dirty = true;
                    runtime_log::warn(
                        "presence",
                        format!(
                            "会话设备上报失败 uid={} region=cn status={} {}",
                            short_uid(&uid),
                            error.status,
                            truncate(&error.message, 160)
                        ),
                    );
                }
            }
        }

        let now = now_ms();
        if now < entry.next_heartbeat_at_ms {
            continue;
        }
        entry.last_attempt_ms = now;
        match send_heartbeat(&account, device_token.as_deref()).await {
            Ok(seconds) => {
                let now_ok = now_ms();
                entry.last_heartbeat_ok_ms = now_ok;
                entry.next_heartbeat_at_ms = now_ok + seconds * 1000;
                entry.failures = 0;
                entry.last_error.clear();
                dirty = true;
                heartbeats += 1;
                runtime_log::info(
                    "presence",
                    format!(
                        "会话心跳成功 uid={} region=cn next={}s",
                        short_uid(&uid),
                        seconds
                    ),
                );
            }
            Err(error) => {
                entry.failures = entry.failures.saturating_add(1);
                let delay = failure_backoff_ms(entry.failures, error.status);
                entry.next_heartbeat_at_ms = now_ms().saturating_add(delay);
                entry.last_error = format!("heartbeat: {}", truncate(&error.message, 180));
                dirty = true;
                runtime_log::warn(
                    "presence",
                    format!(
                        "会话心跳失败 uid={} region=cn status={} failures={} retry={}ms {}",
                        short_uid(&uid),
                        error.status,
                        entry.failures,
                        delay,
                        truncate(&error.message, 160)
                    ),
                );
                if heartbeat_rejection_proves_session_revoked(
                    &account,
                    error.status,
                    entry.failures,
                    entry.last_heartbeat_ok_ms,
                    now_ms(),
                ) {
                    let changed =
                        account::mark_session_revoked_by_uid_for(Region::Cn, &uid, now_ms());
                    if changed {
                        runtime_log::warn(
                            "presence",
                            format!(
                                "会话心跳连续 401 且本地令牌未过期 ⇒ 标记会话已失效（需重新登录）uid={} failures={}",
                                short_uid(&uid),
                                entry.failures
                            ),
                        );
                    }
                }
            }
        }
    }

    // 清理已不在账号列表中的陈旧条目（避免无限增长）。
    let valid_keys: std::collections::BTreeSet<String> = active_accounts()
        .iter()
        .filter_map(|account| account::get_str(account, "uid"))
        .map(|uid| presence_key(&uid))
        .collect();
    let before = file.accounts.len();
    file.accounts.retain(|key, _| valid_keys.contains(key));
    if file.accounts.len() != before {
        dirty = true;
    }

    if dirty {
        let _ = save_to(&path, &file);
    }
    json!({
        "accounts": valid_keys.len(),
        "reported": reported,
        "heartbeats": heartbeats,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn next_heartbeat_seconds_parses_top_level_and_data_with_clamp() {
        assert_eq!(
            parse_next_heartbeat_seconds(&json!({"next_heartbeat_seconds": 3600})),
            3600
        );
        assert_eq!(
            parse_next_heartbeat_seconds(&json!({"data": {"next_heartbeat_seconds": 420}})),
            420
        );
        // 缺失 / <=0 → 默认 30；过小 / 过大被夹紧。
        assert_eq!(parse_next_heartbeat_seconds(&json!({})), 30);
        assert_eq!(
            parse_next_heartbeat_seconds(&json!({"next_heartbeat_seconds": 0})),
            30
        );
        assert_eq!(
            parse_next_heartbeat_seconds(&json!({"next_heartbeat_seconds": 1})),
            10
        );
        assert_eq!(
            parse_next_heartbeat_seconds(&json!({"next_heartbeat_seconds": 99_999})),
            3600
        );
    }

    #[test]
    fn failure_backoff_matches_guideline() {
        assert_eq!(failure_backoff_ms(1, 500), 30_000);
        assert_eq!(failure_backoff_ms(2, 500), 60_000);
        assert_eq!(failure_backoff_ms(3, 500), 120_000);
        assert_eq!(failure_backoff_ms(4, 500), 240_000);
        assert_eq!(failure_backoff_ms(5, 500), 300_000);
        assert_eq!(failure_backoff_ms(99, 0), 300_000);
        assert_eq!(failure_backoff_ms(1, 404), 1_800_000);
        assert_eq!(failure_backoff_ms(1, 501), 1_800_000);
    }

    #[test]
    fn heartbeat_rejection_only_revokes_confirmed_unexpired_sessions() {
        let now = 1_800_000_000_000i64;
        let account = json!({
            "uid": "u1",
            "access_token": "AT",
            "expiresAt": now + 60_000,
        });
        // 此前成功过 + 本地 token 未过期 + 连续两次 401 ⇒ 可以认定。
        assert!(heartbeat_rejection_proves_session_revoked(
            &account,
            401,
            2,
            now - 60_000,
            now
        ));
        // 第一次 401 只记录失败，不抢跑。
        assert!(!heartbeat_rejection_proves_session_revoked(
            &account,
            401,
            1,
            now - 60_000,
            now
        ));
        // 从未成功过的端点 / 非 401 错误，不能当成会话失效。
        assert!(!heartbeat_rejection_proves_session_revoked(
            &account,
            401,
            5,
            0,
            now
        ));
        assert!(!heartbeat_rejection_proves_session_revoked(
            &account,
            500,
            5,
            now - 60_000,
            now
        ));
        // 本地已过期（可能只是待刷新）、缺 expiresAt、没有明文 token ⇒ 都不标。
        assert!(!heartbeat_rejection_proves_session_revoked(
            &json!({"access_token": "AT", "expiresAt": now}),
            401,
            5,
            now - 60_000,
            now
        ));
        assert!(!heartbeat_rejection_proves_session_revoked(
            &json!({"access_token": "AT"}),
            401,
            5,
            now - 60_000,
            now
        ));
        assert!(!heartbeat_rejection_proves_session_revoked(
            &json!({"expiresAt": now + 60_000}),
            401,
            5,
            now - 60_000,
            now
        ));
    }

    #[test]
    fn presence_headers_follow_official_sample() {
        let account = json!({"access_token": "AT", "uid": "u1"});
        let headers = presence_headers(&account, Some("v3:device-token"), "abcd1234");
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer AT")
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some("axios/1.16.1")
        );
        assert_eq!(
            headers.get("X-Client-Platform").map(String::as_str),
            Some("windows")
        );
        assert_eq!(
            headers.get("X-Client-Product").map(String::as_str),
            Some("WorkBuddy")
        );
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.workbuddy.cn")
        );
        assert_eq!(
            headers.get("Content-Type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(
            headers.get("X-Device-Token").map(String::as_str),
            Some("v3:device-token")
        );
        assert_eq!(
            headers.get("X-Request-Id").map(String::as_str),
            Some("abcd1234")
        );
        assert_eq!(headers.len(), 10);
        // 无令牌时不写 X-Device-Token。
        let without = presence_headers(&account, None, "id");
        assert!(!without.contains_key("X-Device-Token"));
        // 上报额外带设备身份三头，心不跳不带。
        let report = report_headers(&account, Some("v3:report-token"), "id", "dev-id", "host");
        assert_eq!(
            report.get("X-Device-Id").map(String::as_str),
            Some("dev-id")
        );
        assert_eq!(
            report.get("X-Channel-Device-Id").map(String::as_str),
            Some("dev-id")
        );
        assert_eq!(report.get("X-Device-Name").map(String::as_str), Some("host"));
        assert_eq!(
            report.get("X-Device-Token").map(String::as_str),
            Some("v3:report-token")
        );
        assert_eq!(report.len(), 13);
    }

    #[test]
    fn request_id_is_32_hex_chars() {
        let id = request_id();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(request_id(), request_id());
    }

    #[test]
    fn device_id_validation_and_uri_encoding() {
        assert!(is_valid_device_id("36b8f84d-df4e-4d49-b662-bcde71a8764f"));
        assert!(!is_valid_device_id("short"));
        assert!(!is_valid_device_id("UPPER-case-id"));
        assert!(!is_valid_device_id("has space inside"));
        assert_eq!(encode_uri_component("pc-阿明"), "pc-%E9%98%BF%E6%98%8E");
        assert_eq!(encode_uri_component("my host"), "my%20host");
    }

    #[test]
    fn state_roundtrip_and_freshness() {
        let root = std::env::temp_dir().join(format!(
            "bs-presence-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(STATE_FILE_NAME);
        let mut file = PresenceFile::default();
        let now = 1_800_000_000_000i64;
        file.accounts.insert(
            "cn:u1".to_string(),
            PresenceEntry {
                reported_fingerprint: "fp".to_string(),
                next_heartbeat_at_ms: now + 3600_000,
                last_heartbeat_ok_ms: now,
                failures: 0,
                ..Default::default()
            },
        );
        assert!(save_to(&path, &file));
        let loaded = load_from(&path);
        assert_eq!(loaded.accounts["cn:u1"].reported_fingerprint, "fp");
        assert_eq!(loaded.accounts["cn:u1"].last_heartbeat_ok_ms, now);
        // 损坏文件按空状态处理，不 panic。
        std::fs::write(&path, "{not json").unwrap();
        assert!(load_from(&path).accounts.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initial_heartbeat_delay_is_stable_and_bounded() {
        assert_eq!(
            initial_heartbeat_delay_ms("uid-a"),
            initial_heartbeat_delay_ms("uid-a")
        );
        for uid in ["uid-a", "uid-b", "uid-c", "uid-long-0001"] {
            let delay = initial_heartbeat_delay_ms(uid);
            assert!(
                (0..45_000).contains(&delay),
                "相位应落在 0–45 秒内，实际 {delay}"
            );
        }
        assert_ne!(
            initial_heartbeat_delay_ms("uid-a"),
            initial_heartbeat_delay_ms("uid-b"),
            "不同 uid 应错开相位"
        );
    }
}
