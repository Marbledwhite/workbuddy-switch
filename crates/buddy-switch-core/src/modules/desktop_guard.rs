//! 桌面独占守卫（desktop-owner guard）。
//!
//! 背景：WorkBuddy 桌面端与 BuddySwitch 若同时持有**同一个账号**的 refresh token，
//! 两边各自刷新会触发上游 reuse 检测（`12153 refresh token revoked`），把整个
//! token 家族吊销。因此引入「同一账号同一时刻只允许一个刷新者」：
//!
//! - `bs`（默认，无记录）：账号归 BuddySwitch，网关 / 签到 / 积分 / 保活正常使用；
//! - `desktop`：账号归 WorkBuddy 桌面端。客户端**在线**时 BS 侧**冻结**：不进网关池、
//!   不刷新 token、不签到、不查积分；只从桌面端认证文件**只读镜像**最新 token（不调用
//!   刷新接口）。客户端**离线**时 BS 仍可签到 / 积分 / 刷新（刷新后回写桌面认证），
//!   但**网关池默认保留桌面号**（不参与路由，见 [`merge_into_exclusions`]），避免
//!   「网关先用了桌面号、随后桌面又打开」的两边共用窗口。
//! - `quarantine`：中转/隔离态，同样不参与任何刷新与网关使用，待人工处理。
//!
//! 三个触发点（详见 `reconcile_region`）：
//! 1. 启动检测：宿主启动时调用 [`start_watcher`]，先同步一轮再起后台线程；
//! 2. 文件监听：后台线程周期重读桌面认证文件（新旧两种路径都看，取最新者）；
//! 3. 刷新前守卫：[`should_block_refresh`] 在每次真正刷新 token 之前再核对一次，
//!    防止「桌面端刚登录、watcher 还没轮询到」的窗口；
//! 4. 切换钩子：`switch::switch_account_cross` 在写入目标账号前先冻结目标，
//!    写完后调 [`reconcile_region`] 释放旧桌面账号。
//!
//! 失败模式：守卫状态文件损坏按「无冻结」处理（fail-open 不会破坏账号库）；
//! 但桌面认证文件可读且 uid 命中池内账号时，冻结判断不依赖状态文件。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::modules::account;
use crate::modules::auth_file;
use crate::modules::config::{self, atomic_write, now_ms};
use crate::modules::region::{region_of, Region};
use crate::modules::runtime_log;

/// 守卫状态文件名（位于 `~/.buddy-switch/`，随 `BUDDY_SWITCH_HOME` 隔离）。
const GUARD_FILE: &str = "desktop_guard.json";

/// 账号归 BuddySwitch（默认态；状态文件中不落记录）。
pub const STATE_BS: &str = "bs";
/// 账号归 WorkBuddy 桌面端独占（冻结）。
pub const STATE_DESKTOP: &str = "desktop";
/// 中转 / 隔离态：不参与刷新与网关，待人工恢复。
pub const STATE_QUARANTINE: &str = "quarantine";

const WATCH_INTERVAL_MS: u64 = 2_500;

static STARTED: AtomicBool = AtomicBool::new(false);
static GUARD_LOCK: Mutex<()> = Mutex::new(());

/// 守卫「冻结集合变化」回调（宿主用来向前端推送即时刷新事件）。
type GuardChangeHook = Box<dyn Fn() + Send + Sync>;
static CHANGE_HOOK: Mutex<Option<GuardChangeHook>> = Mutex::new(None);

/// 注册冻结集合变化回调。可在 [`start_watcher`] 前后任意时刻调用。
pub fn set_change_hook(hook: impl Fn() + Send + Sync + 'static) {
    *CHANGE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
}

fn notify_change_hook() {
    let guard = CHANGE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hook) = guard.as_ref() {
        hook();
    }
}

/// 单条所有权记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardEntry {
    /// 见 `STATE_*`。
    pub state: String,
    /// 进入该状态的时刻（毫秒）。
    pub since_ms: i64,
    /// 人类可读原因：`desktop-current` / `switch-target` / 手动隔离说明等。
    #[serde(default)]
    pub reason: String,
    /// 最近一次从桌面认证文件只读镜像 token 的时刻。
    #[serde(default)]
    pub mirrored_at: i64,
    /// 最近一次已处理过的桌面认证文件指纹（避免每 2.5s 重复解锁/写盘）。
    #[serde(default)]
    pub mirror_fp: String,
    /// 是否已由最近一次现场读取的桌面认证文件确认（启动占位期间为 false）。
    #[serde(default = "default_true")]
    pub confirmed: bool,
    /// 桌面客户端最近一次核对时是否在线。
    ///
    /// `false` = 仅「标记」桌面端上次登录过该账号，不冻结：BS 签到 / 积分 / 网关 /
    /// 刷新照常（刷新成功后回写桌面认证文件保持凭据同步）。旧状态文件缺该字段按
    /// `true`（客户端在线/冻结）兼容读入。
    #[serde(default = "default_true")]
    pub online: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GuardFile {
    #[serde(default = "default_version")]
    version: u32,
    /// key = `wb:cn:<uid>` / `wb:global:<uid>`。
    #[serde(default)]
    entries: BTreeMap<String, GuardEntry>,
    /// 「确认中」占位：scope 在集合中表示旧的桌面归属已清空、尚未确认新的桌面账号。
    #[serde(default)]
    pending: BTreeSet<String>,
    /// 各 scope 最近一次确认桌面登录账号的时刻（毫秒）。
    #[serde(default)]
    confirmed_at: BTreeMap<String, i64>,
    /// 各 scope 进入「读不到桌面认证」状态的起始时刻（毫秒），用于 NotFound 宽限期释放。
    #[serde(default)]
    unknown_since: BTreeMap<String, i64>,
    /// 解冻首轮交接：桌面端独占（冻结）过的账号离开冻结后，BS 第一次刷新前必须先
    /// 确认账号库凭据已对齐客户端最新一代；确认不了就跳过本轮、不拿旧 refresh_token
    /// 打上游。key 同 `entries`，value = 首次标记时刻（毫秒）。
    #[serde(default)]
    handoff_pending: BTreeMap<String, i64>,
}

/// 认证文件**不存在**持续超过该时长，才视为桌面端已登出并释放冻结（防止误删/误判）。
const MISSING_GRACE_MS: i64 = 30_000;

fn default_version() -> u32 {
    1
}

/// 一次对账的结果，用于日志与测试。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 当前桌面认证文件里的账号 uid（无则 `None`）。
    pub desktop_uid: Option<String>,
    /// 是否已冻结桌面当前账号。
    pub frozen: bool,
    /// 本次新置为 `desktop` 的 uid（首次检测 / 切换后）。
    pub newly_frozen: Vec<String>,
    /// 本次从 `desktop` 释放回 `bs` 的 uid（归属记录被移除）。
    pub released: Vec<String>,
    /// 本次从「冻结」变为「不冻结」的 uid（客户端退出 ⇒ desktop 仅标记，或记录被释放）。
    pub newly_unfrozen: Vec<String>,
    /// 本次从桌面认证文件镜像了新 token 的 uid。
    pub mirrored: Vec<String>,
    /// 核对时 WorkBuddy 桌面客户端主进程是否在线（离线时桌面归属仅作标记）。
    pub client_online: bool,
}

/// `wb:cn` / `wb:global`。
pub fn scope_key(region: Region) -> String {
    format!("wb:{}", region.as_str())
}

fn entry_key(region: Region, uid: &str) -> String {
    format!("{}:{}", scope_key(region), uid)
}

fn guard_file_path() -> PathBuf {
    config::store_dir().join(GUARD_FILE)
}

fn read_guard_at(path: &Path) -> GuardFile {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<GuardFile>(&text).unwrap_or_default(),
        Err(_) => GuardFile::default(),
    }
}

fn write_guard_at(path: &Path, state: &GuardFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut out = state.clone();
    if out.version == 0 {
        out.version = 1;
    }
    let text = serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?;
    atomic_write(path, &text).map_err(|e| e.to_string())
}

/// 桌面端认证文件候选路径（**只读探测**）：与 `auth_file::auth_candidates_for`
/// 同一口径 —— 新版 `~/.workbuddy/auth/…`（Global `~/.workbuddy-ai/auth/…`）在前，
/// 旧版 CodeBuddyExtension 路径随后，最终按 mtime 取最新的一份。
fn desktop_auth_paths(region: Region) -> Vec<PathBuf> {
    auth_file::auth_candidates_for(region)
}

/// 桌面端是否**真正在线**（主进程在运行）。
///
/// 仅「认证文件存在」不等于持有：客户端关掉后文件仍保留上次登录，此时 BS 应当
/// 正常使用该账号（签到/积分/刷新），只保留归属**标记**。真正的独占只在客户端
/// 在运行时成立。Windows 用 Toolhelp 枚举（微秒级，无子进程）；
/// 其它平台/枚举失败回退到既有进程探测。
fn desktop_client_online(region: Region) -> bool {
    #[cfg(target_os = "windows")]
    {
        if let Some(online) = windows_client_process_online(region) {
            return online;
        }
        return crate::modules::process::is_workbuddy_running_for(region);
    }
    #[cfg(not(target_os = "windows"))]
    {
        crate::modules::process::is_workbuddy_running_for(region)
    }
}

/// 进程映像名是否属于该 region 的 WorkBuddy 桌面客户端主进程。
///
/// WorkBuddy 5.13+ 的 CN 主进程是 `WorkBuddy-app.exe`（旧版 `WorkBuddy.exe`）；
/// 插件子进程 `workbuddy-cu.exe` / `workbuddy-cua.exe` 与 BS 自身都不计入。
/// Global 主进程沿用 `WorkBuddyAI.exe` / `WorkBuddy AI.exe` 系。
fn client_image_matches(region: Region, name: &str) -> bool {
    let trimmed = name.trim().trim_matches('"');
    let file = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    let lower = file.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match region {
        Region::Cn => matches!(stem, "workbuddy" | "workbuddy-app"),
        Region::Global => matches!(
            stem,
            "workbuddyai"
                | "workbuddy ai"
                | "workbuddyai-app"
                | "workbuddy ai-app"
                | "codebuddyai"
                | "codebuddy ai"
        ),
    }
}

/// Windows：一次 `CreateToolhelp32Snapshot` 枚举全部进程名，判断该 region 是否在线。
#[cfg(target_os = "windows")]
fn windows_client_process_online(region: Region) -> Option<bool> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut online = false;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if client_image_matches(region, &name) {
                    online = true;
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        Some(online)
    }
}

/// 条目是否处于「冻结」语义：人工隔离（quarantine），或桌面端独占且客户端**在线**。
/// 离线桌面归属只是标记，不冻结。
fn entry_frozen(entry: &GuardEntry) -> bool {
    entry.state == STATE_QUARANTINE || (entry.state == STATE_DESKTOP && entry.online)
}

/// 桌面认证读数的内部形态。
struct DesktopAuth {
    uid: String,
    root: Value,
}

/// 现场读取桌面认证文件的结果：区分「确实不存在」与「存在但读不出来」。
///
/// 后者多半是桌面端正在写文件（半截 JSON）或权限抖动，绝不能当成登出去释放冻结。
enum DesktopAuthProbe {
    /// 读到有效且域匹配的认证文件。
    Found(DesktopAuth),
    /// 所有候选路径都不存在（桌面端未登录 / 已登出）。
    Missing,
    /// 有文件存在，但读失败 / 解析失败 / 域不匹配（视为正在写入）。
    Unreadable,
}

/// 读取「当前最可能生效」的桌面认证文件。
///
/// 主路径（新版 `~/.workbuddy/auth/…`）存在时**只认主路径**，不再被旧版
/// CodeBuddyExtension 残留（mtime 更新或更旧）干扰；主路径不存在时才回退旧候选。
/// 是否冻结另由 [`desktop_client_online`] 决定：客户端离线时这里读到的只是**标记**。
fn probe_desktop_auth(region: Region) -> DesktopAuthProbe {
    let mut existing: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let candidates = desktop_auth_paths(region);
    let primary = candidates.first().cloned();
    if let Some(path) = primary.as_ref() {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.is_file() {
                if let Ok(mtime) = meta.modified() {
                    existing.push((mtime, path.clone()));
                }
            }
        }
    }
    if existing.is_empty() {
        for path in candidates.iter().skip(1) {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(mtime) = meta.modified() else { continue };
            existing.push((mtime, path.clone()));
        }
    }
    if existing.is_empty() {
        return DesktopAuthProbe::Missing;
    }
    // 同一层级多份候选时按 mtime 取最新优先；最新的那份坏了不立刻判空，继续看下一份。
    existing.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in existing {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        // 有域信息时必须与目标 region 一致，避免把国际版认证误算成国内版账号。
        if let Some(domain) = auth_file::credential_domain(&root) {
            if region_of(&domain) != region {
                continue;
            }
        }
        let Some(uid) = desktop_uid_from_root(&root) else {
            continue;
        };
        return DesktopAuthProbe::Found(DesktopAuth { uid, root });
    }
    DesktopAuthProbe::Unreadable
}

/// 现场读取桌面端当前登录账号（无 / 读不出均为 `None`）。
fn current_desktop_auth(region: Region) -> Option<DesktopAuth> {
    match probe_desktop_auth(region) {
        DesktopAuthProbe::Found(auth) => Some(auth),
        _ => None,
    }
}

/// 从认证 JSON 提取当前登录账号 uid。
pub fn desktop_uid_from_root(root: &Value) -> Option<String> {
    let uid = root
        .get("account")
        .and_then(|a| a.get("uid"))
        .and_then(Value::as_str)
        .or_else(|| root.get("uid").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(uid.to_string())
}

/// 读取桌面端当前登录 uid（供外部诊断/测试/UI 使用）。
pub fn current_desktop_uid(region: Region) -> Option<String> {
    current_desktop_auth(region).map(|a| a.uid)
}

/// 桌面认证 `auth` 段的指纹：token 轮换 / 刷新都会改变它，用于避免每 2.5s
/// 重复解锁（解锁要起一次客户端子进程）和重复写账号库。
fn desktop_auth_fingerprint(root: &Value) -> String {
    use std::hash::{Hash, Hasher};
    let auth = root.get("auth").cloned().unwrap_or(Value::Null);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    auth.to_string().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// 将桌面认证里的最新 token 只读镜像进账号库（**不发起任何刷新请求**）。
///
/// WorkBuddy 5.6+ 的认证文件里 token 是 `$wbEncrypted` 加密信封，而库里的账号
/// 可能是明文（登录 / 上次刷新所得）。直接照抄信封会把明文覆盖成 BS 用不了的
/// 密文（签到 / 积分立刻报「加密信封态」），所以先在本机解锁成明文；解不开就
/// **跳过凭据字段**，保留库里原有明文。
fn mirror_desktop_account_locked(region: Region, uid: &str, root: &Value) -> bool {
    let Some(mut imported) = auth_file::import_from_auth_root_for(region, root.clone()) else {
        return false;
    };
    let imported_uid = account::get_str(&imported, "uid").unwrap_or_default();
    if !imported_uid.is_empty() && imported_uid != uid {
        return false;
    }
    let mut tokens_locked = account::is_envelope(&imported, "access_token")
        || account::is_envelope(&imported, "refresh_token");
    if tokens_locked {
        match crate::modules::at_rest::unlock_account_for(region, &imported) {
            Ok(Some(unlocked)) => {
                if !account::is_envelope(&unlocked, "access_token")
                    && !account::is_envelope(&unlocked, "refresh_token")
                {
                    imported = unlocked;
                    tokens_locked = false;
                }
            }
            Ok(None) => {}
            Err(error) => {
                runtime_log::warn(
                    "desktop-guard",
                    format!("桌面凭据信封解锁失败（{uid}，{}）", error.code()),
                );
            }
        }
    }
    if tokens_locked {
        // 解不开信封：只更新过期时间等元数据，绝不拿信封覆盖库里明文凭据。
        runtime_log::warn(
            "desktop-guard",
            format!("桌面凭据仍是信封态（{uid}），保留账号库原凭据、跳过凭据镜像"),
        );
    }
    let mut accounts = account::load_accounts_for(region);
    let Some(existing) = accounts
        .iter_mut()
        .find(|a| account::resolve_account_key(a, uid))
    else {
        return false;
    };
    let mut changed = false;
    for field in [
        "access_token",
        "refresh_token",
        "token_type",
        "expiresAt",
        "refreshExpiresAt",
        "auth_raw",
        "profile_raw",
        "domain",
    ] {
        if tokens_locked && matches!(field, "access_token" | "refresh_token" | "auth_raw") {
            continue;
        }
        let Some(new_value) = imported.get(field) else {
            continue;
        };
        if new_value.is_null() {
            continue;
        }
        // 只镜像真正的凭据/快照字段；不碰备注、分组、id 等 BS 侧元数据。
        if existing.get(field) == Some(new_value) {
            continue;
        }
        if let Some(obj) = existing.as_object_mut() {
            obj.insert(field.to_string(), new_value.clone());
            changed = true;
        }
    }
    // 桌面端刚写入的新凭据一定比旧标记新鲜，清掉旧的重新登录标记。
    if changed {
        if let Some(obj) = existing.as_object_mut() {
            obj.remove("needs_relogin");
            obj.remove("needs_relogin_reason");
            obj.remove("session_revoked_at");
            obj.remove("refresh_transient_error");
        }
        if account::save_accounts_for(region, &accounts).is_err() {
            return false;
        }
    }
    changed
}

/// 对账单个 region：读取桌面认证 → 冻结当前桌面账号 → 释放其它桌面态账号 → 镜像 token。
///
/// 幂等；后台 watcher 每 2.5 秒调用，刷新前守卫与切号钩子也会调用。
pub fn reconcile_region(region: Region) -> ReconcileReport {
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reconcile_region_inner(region, false)
}

fn reconcile_region_inner(region: Region, boot: bool) -> ReconcileReport {
    let path = guard_file_path();
    let mut state = read_guard_at(&path);
    let before = state.clone();
    let mut report = ReconcileReport::default();
    let scope = scope_key(region);
    let scope_prefix = format!("{scope}:");
    let now = now_ms();

    // 0. 启动占位：先清掉上一轮遗留的 desktop 记录（quarantine 保留）并标记「确认中」，
    //    随后立刻用现场读取的桌面认证重新冻结正确账号（同一临界区内完成，外部看不到
    //    未冻结窗口；确认不到账号时保持空占位，不沿用旧归属）。
    //    例外：启动瞬间桌面认证文件存在但读不出来（正在写入）→ 保留上一轮冻结，避免碰撞。
    let probe = probe_desktop_auth(region);
    let online = desktop_client_online(region);
    report.client_online = online;
    if boot {
        state.pending.insert(scope.clone());
        if matches!(probe, DesktopAuthProbe::Unreadable) {
            state.unknown_since.entry(scope.clone()).or_insert(now);
            for (key, entry) in state.entries.iter_mut() {
                if key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP {
                    entry.confirmed = false;
                }
            }
        } else {
            let stale: Vec<String> = state
                .entries
                .iter()
                .filter(|(key, entry)| {
                    key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in stale {
                state.entries.remove(&key);
            }
        }
    }

    match &probe {
        DesktopAuthProbe::Found(auth) => {
            report.desktop_uid = Some(auth.uid.clone());
            // 1. 释放不再被桌面端持有的旧 desktop 记录（quarantine 保留）。
            let stale: Vec<(String, String)> = state
                .entries
                .iter()
                .filter(|(key, entry)| {
                    key.starts_with(&scope_prefix)
                        && entry.state == STATE_DESKTOP
                        && uid_from_entry_key(key) != auth.uid.as_str()
                })
                .map(|(key, _)| (key.clone(), uid_from_entry_key(key).to_string()))
                .collect();
            for (key, uid) in stale {
                state.entries.remove(&key);
                report.released.push(uid);
            }

            // 2. 标记 / 冻结桌面端当前账号 + 在线时只读镜像 token。
            //    只有账号确实存在于本 region 账号库时才需要记录（否则 BS 根本不持有它）。
            let exists = account::load_accounts_for(region)
                .iter()
                .any(|a| account::resolve_account_key(a, &auth.uid));
            if exists {
                let key = entry_key(region, &auth.uid);
                let was_frozen = state.entries.get(&key).map(entry_frozen).unwrap_or(false);
                let entry = state.entries.entry(key).or_insert_with(|| GuardEntry {
                    state: STATE_DESKTOP.to_string(),
                    since_ms: now,
                    reason: "desktop-current".to_string(),
                    mirrored_at: 0,
                    mirror_fp: String::new(),
                    confirmed: true,
                    online,
                });
                // quarantine 是人工显式状态，对账不覆盖；desktop 保持原 since。
                if entry.state == STATE_DESKTOP || entry.state == STATE_QUARANTINE {
                    if entry.state == STATE_DESKTOP {
                        entry.online = online;
                    }
                    entry.confirmed = true;
                    report.frozen = entry_frozen(entry);
                    if entry_frozen(entry) && !was_frozen {
                        report.newly_frozen.push(auth.uid.clone());
                    }
                    // 只有桌面端在线才是「独占」：镜像桌面最新 token 到 BS。
                    // 离线时 BS 是唯一刷新者，token 以 BS 为准（刷新成功后回写桌面文件）。
                    if entry.state == STATE_DESKTOP && online {
                        let fp = desktop_auth_fingerprint(&auth.root);
                        if entry.mirror_fp != fp {
                            let mirrored =
                                mirror_desktop_account_locked(region, &auth.uid, &auth.root);
                            if mirrored {
                                report.mirrored.push(auth.uid.clone());
                                entry.mirrored_at = now;
                            }
                            entry.mirror_fp = fp;
                        }
                    }
                }
            }
            // 已确认桌面当前账号：结束占位，记录确认时间（只在占位结束 / 新冻结时写，
            // 避免每轮 watcher 都写盘）。
            let was_pending = before.pending.contains(&scope);
            state.pending.remove(&scope);
            state.unknown_since.remove(&scope);
            if was_pending
                || !report.newly_frozen.is_empty()
                || !state.confirmed_at.contains_key(&scope)
            {
                state.confirmed_at.insert(scope.clone(), now);
            }
        }
        DesktopAuthProbe::Unreadable => {
            // 文件存在但读不出来（桌面端正在写入 / 半截 JSON）：**保留原归属**，
            // 只标记为未确认，避免「刷新瞬间被释放 → BS 拿旧 token 撞上桌面轮换」。
            // 在线状态按现场检测更新：客户端已退出时降级为仅标记（不冻结）。
            state.pending.insert(scope.clone());
            state.unknown_since.entry(scope.clone()).or_insert(now);
            for (key, entry) in state.entries.iter_mut() {
                if key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP {
                    entry.confirmed = false;
                    entry.online = online;
                    report.frozen |= entry_frozen(entry);
                }
            }
        }
        DesktopAuthProbe::Missing => {
            // 所有候选文件都不存在（登出 / 未登录）：宽限期内先保留归属（防止误删/瞬时缺失），
            // 超过宽限期才释放为 bs 并保持「确认中」空占位。
            state.pending.insert(scope.clone());
            let since = *state.unknown_since.entry(scope.clone()).or_insert(now);
            if now - since >= MISSING_GRACE_MS {
                let stale: Vec<(String, String)> = state
                    .entries
                    .iter()
                    .filter(|(key, entry)| {
                        key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP
                    })
                    .map(|(key, _)| (key.clone(), uid_from_entry_key(key).to_string()))
                    .collect();
                for (key, uid) in stale {
                    state.entries.remove(&key);
                    report.released.push(uid);
                }
            } else {
                for (key, entry) in state.entries.iter_mut() {
                    if key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP {
                        entry.confirmed = false;
                        entry.online = online;
                        report.frozen |= entry_frozen(entry);
                    }
                }
            }
        }
    }

    // 2.4 冻结期间桌面端随时可能轮换 token：凡处于 desktop 且在线（冻结）的账号，
    //     记下「解冻首轮交接待确认」。冻结时必拦刷新，标记会一直留到解冻后由刷新路径
    //     成功核对代次才清除（清除失败则一直跳过，不冒险重放旧 refresh_token）。
    let frozen_now: Vec<String> = state
        .entries
        .iter()
        .filter(|(key, entry)| {
            key.starts_with(&scope_prefix) && entry.state == STATE_DESKTOP && entry.online
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in frozen_now {
        state.handoff_pending.entry(key).or_insert(now);
    }

    // 2.5 统计本轮由冻结变为不冻结的账号（客户端退出 ⇒ 仅标记；记录被释放/降级）。
    {
        let scope_prefix = format!("{}:", scope_key(region));
        for (key, entry) in &before.entries {
            if key.starts_with(&scope_prefix) && entry_frozen(entry) {
                let still_frozen = state.entries.get(key).map(entry_frozen).unwrap_or(false);
                if !still_frozen {
                    report
                        .newly_unfrozen
                        .push(uid_from_entry_key(key).to_string());
                }
            }
        }
    }

    // 3. 仅在有变化时落盘，避免每 2.5 秒无谓写盘（也让外部 watcher 的 mtime 稳定）。
    if before.entries != state.entries
        || before.version != state.version
        || before.pending != state.pending
        || before.confirmed_at != state.confirmed_at
        || before.unknown_since != state.unknown_since
        || before.handoff_pending != state.handoff_pending
    {
        if let Err(error) = write_guard_at(&path, &state) {
            runtime_log::warn("desktop-guard", format!("写状态失败：{error}"));
        }
    }

    if !report.newly_frozen.is_empty()
        || !report.newly_unfrozen.is_empty()
        || !report.released.is_empty()
        || boot
    {
        runtime_log::info(
            "desktop-guard",
            format!(
                "{} 所有权对账{}：冻结 {:?}，解冻 {:?}，释放 {:?}，桌面当前 {:?}",
                scope_key(region),
                if boot { "（启动确认）" } else { "" },
                report.newly_frozen,
                report.newly_unfrozen,
                report.released,
                report.desktop_uid
            ),
        );
    }
    if !report.newly_frozen.is_empty()
        || !report.newly_unfrozen.is_empty()
        || !report.released.is_empty()
    {
        notify_change_hook();
    }
    report
}

fn uid_from_entry_key(key: &str) -> &str {
    key.rsplit(':').next().unwrap_or("")
}

/// 对全部 WorkBuddy region 对账（`Region::all()`）。
pub fn reconcile_all() -> Vec<(Region, ReconcileReport)> {
    Region::all()
        .into_iter()
        .map(|region| (region, reconcile_region(region)))
        .collect()
}

/// 启动对账：每个 region 先置空占位，再用现场读数确认并冻结桌面端当前账号。
pub fn boot_reconcile_all() -> Vec<(Region, ReconcileReport)> {
    Region::all()
        .into_iter()
        .map(|region| {
            let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            (region, reconcile_region_inner(region, true))
        })
        .collect()
}

fn load_state() -> GuardFile {
    read_guard_at(&guard_file_path())
}

/// 读取某 region 下被冻结（desktop 且客户端在线，或 quarantine）的 uid 集合（来自状态文件）。
pub fn frozen_uids_from_state(region: Region) -> HashSet<String> {
    let prefix = format!("{}:", scope_key(region));
    let state = load_state();
    state
        .entries
        .iter()
        .filter(|(key, entry)| key.starts_with(&prefix) && entry_frozen(entry))
        .map(|(key, _)| uid_from_entry_key(key).to_string())
        .collect()
}

/// 读取某 region 当前应被冻结的 uid 集合（状态文件 + 在线时现场读取桌面认证文件兜底）。
pub fn frozen_uids_live(region: Region) -> HashSet<String> {
    let mut uids = frozen_uids_from_state(region);
    if desktop_client_online(region) {
        if let Some(auth) = current_desktop_auth(region) {
            uids.insert(auth.uid);
        }
    }
    uids
}

/// 某 region 的桌面当前账号 uid 集合（`state=desktop`，**不要求客户端在线**）。
///
/// 与 [`frozen_uids_from_state`] 的区别：这里把离线 `desktop` 条目也算进去。客户端关掉
/// 后认证文件仍在，该账号仍是「桌面号」；网关默认保留它，不把它当普通池号。
pub fn desktop_owned_uids_from_state(region: Region) -> HashSet<String> {
    let prefix = format!("{}:", scope_key(region));
    let state = load_state();
    state
        .entries
        .iter()
        .filter(|(key, entry)| key.starts_with(&prefix) && entry.state == STATE_DESKTOP)
        .map(|(key, _)| uid_from_entry_key(key).to_string())
        .collect()
}

/// 桌面当前账号 uid 集合（状态文件 + 现场认证文件兜底；不看 online）。
///
/// 供管理面标记「桌面保留」用；释放某个号的桌面归属只能靠桌面端切到别的账号
/// （或登出后对账释放），不能靠网关的「取消排除」绕过。
pub fn desktop_owned_uids_live(region: Region) -> HashSet<String> {
    let mut uids = desktop_owned_uids_from_state(region);
    if let Some(auth) = current_desktop_auth(region) {
        uids.insert(auth.uid);
    }
    uids
}

/// 网关池默认保留的 uid：冻结 / 隔离的号 + **所有桌面当前账号（含客户端离线）**。
///
/// 与 [`frozen_uids_live`] 的区别只在离线桌面号：后者按「谁此刻能占着凭据」判，离线时
/// 允许 BS 做签到 / 积分 / 刷新；这里按「谁属于桌面」判，离线也不让网关路由它。
pub fn gateway_reserved_uids_live(region: Region) -> HashSet<String> {
    let mut uids = frozen_uids_live(region);
    uids.extend(desktop_owned_uids_live(region));
    uids
}

/// 某 uid 是否由桌面端独占 / 被隔离（基于状态；watcher 维护）。
pub fn is_uid_frozen(region: Region, uid: &str) -> bool {
    if uid.is_empty() {
        return false;
    }
    let state = load_state();
    state
        .entries
        .get(&entry_key(region, uid))
        .map(entry_frozen)
        .unwrap_or(false)
}

/// 现场判定：状态文件（按在线语义）或「客户端在线且桌面认证指向该 uid」任一即冻结。
pub fn is_uid_frozen_live(region: Region, uid: &str) -> bool {
    if uid.is_empty() {
        return false;
    }
    if is_uid_frozen(region, uid) {
        return true;
    }
    desktop_client_online(region)
        && current_desktop_auth(region).map(|a| a.uid) == Some(uid.to_string())
}

/// 账号列表 / 详情上的桌面冲突标记（给前端账号卡片、表格展示用）。
///
/// 返回值：`Some("desktop")` = 被 WorkBuddy 桌面端占用（冻结，不参与账号池轮换 /
/// 签到 / 保活 / 积分查询）；`Some("quarantine")` = 隔离态；`None` = 正常。
///
/// 只读守卫状态文件（watcher 每 2.5s 对账），**不做进程探测**：
/// 账号列表是高频只读路径，不能为了一个徽标对每个账号跑一次 tasklist。
/// 在线语义由状态文件的 `online` 字段承载（与 [`entry_frozen`] 同一判据）。
pub fn account_guard_state(region: Region, uid: &str) -> Option<&'static str> {
    if uid.is_empty() {
        return None;
    }
    let state = load_state();
    let entry = state.entries.get(&entry_key(region, uid))?;
    if entry.state == STATE_QUARANTINE {
        Some("quarantine")
    } else if entry_frozen(entry) {
        Some("desktop")
    } else {
        None
    }
}

/// 账号「解冻首轮交接待确认」的标记时刻（毫秒）；`None` = 无需交接确认。
///
/// 只读状态文件，不做进程探测。刷新路径据此决定：必须先在回捕/对齐确认后才允许
/// 向游提交 refresh_token。
pub fn handoff_pending_since(region: Region, uid: &str) -> Option<i64> {
    if uid.is_empty() {
        return None;
    }
    let state = load_state();
    state.handoff_pending.get(&entry_key(region, uid)).copied()
}

/// 账号是否处于「解冻首轮交接待确认」（桌面端独占结束后，尚未核对过代次）。
pub fn handoff_pending(region: Region, uid: &str) -> bool {
    handoff_pending_since(region, uid).is_some()
}

/// 清除某账号的「解冻首轮交接」标记（回捕成功或确认账号库已对齐客户端那一代后调用）。
pub fn clear_handoff_pending(region: Region, uid: &str) -> bool {
    if uid.is_empty() {
        return false;
    }
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = guard_file_path();
    let mut state = read_guard_at(&path);
    if state.handoff_pending.remove(&entry_key(region, uid)).is_none() {
        return false;
    }
    if let Err(error) = write_guard_at(&path, &state) {
        runtime_log::warn(
            "desktop-guard",
            format!("清除交接标记失败（{uid}）：{error}"),
        );
        return false;
    }
    runtime_log::info(
        "desktop-guard",
        format!("{uid} 解冻首轮交接已确认（凭据与客户端最新一代对齐）"),
    );
    true
}

/// 账号对象是否处于冻结态（按 uid 判定）。
pub fn is_account_frozen(region: Region, account: &Value) -> bool {
    let uid = account::get_str(account, "uid").unwrap_or_default();
    is_uid_frozen_live(region, &uid)
}

/// 刷新前守卫：在真正发起 token 刷新之前调用。
///
/// 只有桌面客户端**在线**且当前登录本账号时才拦截；客户端离线时桌面归属只是
/// 标记，BS 正常刷新（成功后 [`sync_back_to_desktop_auth`] 会回写桌面认证文件）。
/// 返回 `true` = 禁止 BS 刷新该账号（调用方不得发起刷新请求）。
pub fn should_block_refresh(region: Region, account: &Value) -> bool {
    let uid = account::get_str(account, "uid").unwrap_or_default();
    if uid.is_empty() {
        return false;
    }
    let online = desktop_client_online(region);
    // 桌面端在线且当前登录本账号：立即对账并拦截（不依赖 watcher 轮询窗口）。
    if online && current_desktop_uid(region).as_deref() == Some(uid.as_str()) {
        let _ = reconcile_region(region);
        return true;
    }
    // 状态文件兜底：quarantine 始终拦截；desktop 仅客户端在线时拦截。
    let state = load_state();
    match state.entries.get(&entry_key(region, &uid)) {
        Some(entry) if entry.state == STATE_QUARANTINE => true,
        Some(entry) if entry.state == STATE_DESKTOP => entry.online && online,
        _ => false,
    }
}

/// 数值 / 数字字符串形式的毫秒时间戳（与 `refresh::epoch_ms` 同口径）。
fn epoch_ms_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 桌面认证文件里的凭据代次是否**比账号库这一代更新**（`auth.expiresAt` 更晚）。
///
/// 对齐上游 #335 的回写降级保护：客户端文件已是更新一代时，把账号库里的旧代写回去
/// 等于让客户端回退到被轮换过的 refresh token，下一次续期触发 reuse detection，
/// 整族吊销（12153）。此时宁可跳过回写，等客户端自己落盘后由回捕取新代。
fn client_generation_is_newer(account: &Value, client_root: &Value) -> bool {
    match (
        epoch_ms_value(account.get("expiresAt")),
        epoch_ms_value(client_root.pointer("/auth/expiresAt")),
    ) {
        (Some(ours), Some(client)) => client > ours,
        _ => false,
    }
}

/// 离线标记账号在 BS 刷新成功后，把最新凭据回写桌面认证文件。
///
/// 桌面端离线期间 BS 是唯一刷新者；若不同步，桌面端下次启动会拿旧的 refresh token
/// 再刷新，撞上 reuse 检测（`12153`）。仅在客户端离线、账号为 desktop 离线标记、
/// 且认证文件当前 uid 与该账号一致时写回；客户端文件代次更新时跳过（防降级）。
/// 失败告警返回 `false`（不阻断刷新）。
pub fn sync_back_to_desktop_auth(region: Region, account: &Value) -> bool {
    let uid = account::get_str(account, "uid").unwrap_or_default();
    if uid.is_empty() || desktop_client_online(region) {
        return false;
    }
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state = read_guard_at(&guard_file_path());
    let Some(entry) = state.entries.get(&entry_key(region, &uid)) else {
        return false;
    };
    if entry.state != STATE_DESKTOP || entry.online {
        return false;
    }
    let auth = match probe_desktop_auth(region) {
        DesktopAuthProbe::Found(auth) if auth.uid == uid => auth,
        _ => return false,
    };
    if client_generation_is_newer(account, &auth.root) {
        runtime_log::info(
            "desktop-guard",
            format!("客户端认证文件已是更新一代，跳过向 {uid} 回写旧代（防降级）"),
        );
        return false;
    }
    match auth_file::write_account_to_auth_file_for(region, account) {
        Ok(()) => {
            runtime_log::info(
                "desktop-guard",
                format!("离线标记账号 {uid} 刷新后已回写桌面认证文件"),
            );
            true
        }
        Err(error) => {
            runtime_log::warn(
                "desktop-guard",
                format!("回写桌面认证文件失败（{uid}）：{error}"),
            );
            false
        }
    }
}

/// 解锁账号库里仍是加密信封态的凭据（修复旧版镜像曾把信封直接覆盖明文的历史记录）。
///
/// 只处理 `access_token` / `refresh_token` 仍是 `$wbEncrypted` 信封的账号：借本机
/// WorkBuddy 客户端把信封解成明文并写回账号库；解不开保持原样并记录日志。返回修复条数。
pub fn repair_envelope_accounts(region: Region) -> usize {
    let mut accounts = account::load_accounts_for(region);
    let mut repaired = 0usize;
    for acc in accounts.iter_mut() {
        if !account::is_envelope(acc, "access_token") && !account::is_envelope(acc, "refresh_token")
        {
            continue;
        }
        let uid = account::get_str(acc, "uid").unwrap_or_default();
        match crate::modules::at_rest::unlock_account_for(region, acc) {
            Ok(Some(unlocked)) => {
                let mut changed = false;
                for field in ["access_token", "refresh_token", "nickname"] {
                    if let Some(value) = unlocked.get(field) {
                        if value.is_string() && acc.get(field) != Some(value) {
                            acc[field] = value.clone();
                            changed = true;
                        }
                    }
                }
                if changed {
                    if let Some(obj) = acc.as_object_mut() {
                        // 信封只是 BS 用不了，不等于上游吊销；解锁后清掉仅由信封造成的重登录标记。
                        let envelope_reason = obj
                            .get("needs_relogin_reason")
                            .and_then(Value::as_str)
                            .is_some_and(|reason| reason.contains("加密信封"));
                        if envelope_reason {
                            obj.remove("needs_relogin");
                            obj.remove("needs_relogin_reason");
                        }
                    }
                    repaired += 1;
                    runtime_log::info(
                        "desktop-guard",
                        format!("账号 {uid} 的信封凭据已解锁为明文"),
                    );
                }
            }
            Ok(None) => {}
            Err(error) => runtime_log::warn(
                "desktop-guard",
                format!("账号 {uid} 信封凭据解锁失败（{}）", error.code()),
            ),
        }
    }
    if repaired > 0 {
        if let Err(error) = account::save_accounts_for(region, &accounts) {
            runtime_log::warn("desktop-guard", format!("写回解锁后的账号库失败：{error}"));
            return 0;
        }
    }
    repaired
}

/// 把冻结账号与**桌面当前账号**合并进网关池的排除表（内存态，不写用户排除文件）。
///
/// 桌面账号默认保留：**即使客户端离线**也不参与网关路由，避免「浏览器/其他 agent 走网关
/// 先用桌面号、随后 WorkBuddy 又打开」时两边共用同一登录态；释放归属请切换桌面账号。
/// 排除语义与用户手动排除一致：自动选号 / 粘性 / 指定账号 / 冷却兜底全部跳过。
pub fn merge_into_exclusions(region: Region, map: &mut BTreeMap<String, String>) {
    let desktop_owned = desktop_owned_uids_live(region);
    for uid in gateway_reserved_uids_live(region) {
        let note = if desktop_owned.contains(&uid) {
            "desktop current account (reserved)"
        } else {
            "desktop-guard (frozen)"
        };
        map.entry(uid).or_insert_with(|| note.to_string());
    }
}

/// 按冻结集合过滤账号列表（用于后台任务：签到 / 积分 / 轮换等）。
pub fn filter_active_accounts(region: Region, accounts: Vec<Value>) -> Vec<Value> {
    let frozen = frozen_uids_live(region);
    if frozen.is_empty() {
        return accounts;
    }
    accounts
        .into_iter()
        .filter(|account| {
            let uid = account::get_str(account, "uid").unwrap_or_default();
            !frozen.contains(&uid)
        })
        .collect()
}

/// 读取某 region 的非冻结账号（CN 包装见 [`load_active_accounts`]）。
pub fn load_active_accounts_for(region: Region) -> Vec<Value> {
    filter_active_accounts(region, account::load_accounts_for(region))
}

/// 读取 CN 非冻结账号。
pub fn load_active_accounts() -> Vec<Value> {
    load_active_accounts_for(Region::Cn)
}

/// 切换钩子用：在把目标账号写入桌面认证文件**之前**先冻结目标。
///
/// 之后 `switch_account_cross` 结束时会调用 [`reconcile_region`] 校正真实状态
/// （写失败会按桌面认证文件的实际 uid 回滚冻结）。
pub fn mark_desktop_owned(region: Region, uid: &str, reason: &str) {
    if uid.is_empty() {
        return;
    }
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = guard_file_path();
    let mut state = read_guard_at(&path);
    let key = entry_key(region, uid);
    let now = now_ms();
    let online = desktop_client_online(region);
    let entry = state.entries.entry(key).or_insert_with(|| GuardEntry {
        state: STATE_DESKTOP.to_string(),
        since_ms: now,
        reason: reason.to_string(),
        mirrored_at: 0,
        mirror_fp: String::new(),
        confirmed: true,
        online,
    });
    if entry.state != STATE_DESKTOP {
        entry.state = STATE_DESKTOP.to_string();
        entry.since_ms = now;
    }
    entry.reason = reason.to_string();
    entry.confirmed = true;
    entry.online = online;
    if let Err(error) = write_guard_at(&path, &state) {
        runtime_log::warn("desktop-guard", format!("冻结目标账号失败：{error}"));
    }
}

/// 手动把账号置为隔离态（中转站），并立即从网关池排除。
pub fn mark_quarantine(region: Region, uid: &str, reason: &str) {
    if uid.is_empty() {
        return;
    }
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = guard_file_path();
    let mut state = read_guard_at(&path);
    let now = now_ms();
    state.entries.insert(
        entry_key(region, uid),
        GuardEntry {
            state: STATE_QUARANTINE.to_string(),
            since_ms: now,
            reason: reason.to_string(),
            mirrored_at: 0,
            mirror_fp: String::new(),
            confirmed: true,
            online: desktop_client_online(region),
        },
    );
    if let Err(error) = write_guard_at(&path, &state) {
        runtime_log::warn("desktop-guard", format!("隔离账号失败：{error}"));
    }
}

/// 手动解除冻结/隔离（归还给 BS）。若桌面端仍登录该账号，下一轮对账会再次冻结它。
pub fn release_to_bs(region: Region, uid: &str) -> bool {
    if uid.is_empty() {
        return false;
    }
    let _lock = GUARD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = guard_file_path();
    let mut state = read_guard_at(&path);
    let key = entry_key(region, uid);
    let removed = state.entries.remove(&key).is_some();
    if removed {
        if let Err(error) = write_guard_at(&path, &state) {
            runtime_log::warn("desktop-guard", format!("解除冻结失败：{error}"));
        }
    }
    removed
}

/// 供诊断/测试读取完整状态快照（脱敏：不含 token）。
pub fn status_snapshot() -> Value {
    let state = load_state();
    let mut scopes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (key, entry) in &state.entries {
        let scope = key.rsplit_once(':').map(|(s, _)| s).unwrap_or("");
        scopes.entry(scope.to_string()).or_default().push(json!({
            "uid": uid_from_entry_key(key),
            "state": entry.state,
            "sinceMs": entry.since_ms,
            "reason": entry.reason,
            "mirroredAt": entry.mirrored_at,
            "confirmed": entry.confirmed,
            "online": entry.online,
            "frozen": entry_frozen(entry),
        }));
    }
    json!({
        "version": state.version,
        "desktop": {
            "cn": current_desktop_uid(Region::Cn),
            "global": current_desktop_uid(Region::Global),
        },
        "pending": state.pending.iter().cloned().collect::<Vec<_>>(),
        "confirmedAt": state.confirmed_at,
        "unknownSince": state.unknown_since,
        "entries": scopes,
    })
}

/// 启动守卫：先同步对账一次（**必须在网关/后台循环启动前调用**），再起后台监听线程。
///
/// 幂等：重复调用只会启动一个线程。
pub fn start_watcher() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // 先把旧归属清成「确认中」占位，再用现场读数确认桌面当前账号（一次性原子完成）。
    let _ = boot_reconcile_all();
    let spawned = std::thread::Builder::new()
        .name("desktop-owner-watch".to_string())
        .spawn(|| {
            // 启动时顺手修复历史遗留：旧版镜像把桌面端加密信封直接写进账号库，
            // 会让签到 / 积分永久报「加密信封态」。解成明文后才能离线正常签到。
            for region in Region::all() {
                let _ = repair_envelope_accounts(region);
            }
            loop {
                std::thread::sleep(Duration::from_millis(WATCH_INTERVAL_MS));
                let _ = reconcile_all();
            }
        });
    if let Err(error) = spawned {
        STARTED.store(false, Ordering::SeqCst);
        runtime_log::warn("desktop-guard", format!("后台监听线程启动失败：{error}"));
    } else {
        runtime_log::info(
            "desktop-guard",
            "桌面独占守卫已启动（启动确认 + 2.5s 监听 + 刷新前校验）",
        );
    }
}

/// 测试/隔离用：把守卫状态与账号库操作绑定到自定义目录的底层辅助。
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scope_and_entry_keys_are_region_scoped() {
        assert_eq!(scope_key(Region::Cn), "wb:cn");
        assert_eq!(scope_key(Region::Global), "wb:global");
        assert_eq!(entry_key(Region::Cn, "u1"), "wb:cn:u1");
        assert_eq!(uid_from_entry_key("wb:global:u-2"), "u-2");
    }

    #[test]
    fn desktop_uid_extracted_from_account_or_root() {
        assert_eq!(
            desktop_uid_from_root(&json!({"account": {"uid": "abc"}})),
            Some("abc".into())
        );
        assert_eq!(
            desktop_uid_from_root(&json!({"uid": "  xyz  "})),
            Some("xyz".into())
        );
        assert_eq!(desktop_uid_from_root(&json!({})), None);
        assert_eq!(
            desktop_uid_from_root(&json!({"account": {"uid": "  "}})),
            None
        );
    }

    #[test]
    fn guard_file_roundtrip_and_default_version() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-guard-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let path = dir.join("desktop_guard.json");
        let mut state = GuardFile::default();
        state.entries.insert(
            "wb:cn:u1".to_string(),
            GuardEntry {
                state: STATE_DESKTOP.to_string(),
                since_ms: 123,
                reason: "test".to_string(),
                mirrored_at: 456,
                mirror_fp: String::new(),
                confirmed: true,
                online: true,
            },
        );
        write_guard_at(&path, &state).unwrap();
        let loaded = read_guard_at(&path);
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.entries.get("wb:cn:u1").unwrap().reason, "test");
        // 旧版状态文件（无 confirmed / pending / confirmed_at 字段）按默认值兼容读入
        std::fs::write(
            &path,
            r#"{"version":1,"entries":{"wb:cn:u9":{"state":"desktop","since_ms":1,"reason":"old","mirrored_at":2}}}"#,
        )
        .unwrap();
        let legacy = read_guard_at(&path);
        assert!(legacy.entries.get("wb:cn:u9").unwrap().confirmed);
        assert!(legacy.entries.get("wb:cn:u9").unwrap().online);
        assert!(legacy.pending.is_empty());
        // 损坏文件按空状态处理（fail-open）
        std::fs::write(&path, "{not json").unwrap();
        assert!(read_guard_at(&path).entries.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn handoff_flag_roundtrip_and_scope_isolation() {
        let dir = std::env::temp_dir().join(format!(
            "bs-handoff-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);
        let path = guard_file_path();
        let mut state = GuardFile::default();
        state.handoff_pending.insert("wb:cn:u1".to_string(), 1234);
        write_guard_at(&path, &state).unwrap();

        assert_eq!(handoff_pending_since(Region::Cn, "u1"), Some(1234));
        assert!(handoff_pending(Region::Cn, "u1"));
        assert!(!handoff_pending(Region::Cn, "u2"));
        assert!(!handoff_pending(Region::Global, "u1"));
        assert_eq!(handoff_pending_since(Region::Cn, ""), None);

        // 清除后状态文件里不再有该标记，且幂等（第二次返回 false）
        assert!(clear_handoff_pending(Region::Cn, "u1"));
        assert_eq!(handoff_pending_since(Region::Cn, "u1"), None);
        assert!(!clear_handoff_pending(Region::Cn, "u1"));

        // 旧版状态文件缺 handoff_pending → 默认空，不影响既有数据读取
        std::fs::write(
            &path,
            r#"{"version":1,"entries":{"wb:cn:u9":{"state":"desktop","since_ms":1,"reason":"old","mirrored_at":2}}}"#,
        )
        .unwrap();
        assert!(!handoff_pending(Region::Cn, "u9"));

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn probe_distinguishes_missing_from_unreadable_from_found() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-probe-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);

        // 所有候选都不存在 → Missing（桌面端未登录/已登出）
        assert!(matches!(
            probe_desktop_auth(Region::Cn),
            DesktopAuthProbe::Missing
        ));

        // 文件存在但是半截 JSON（桌面端正在写入）→ Unreadable（不得当成登出释放冻结）
        let auth_path = auth_file::auth_candidates_for(Region::Cn)[0].clone();
        std::fs::create_dir_all(auth_path.parent().unwrap()).unwrap();
        std::fs::write(&auth_path, r#"{"account":{"uid":"u1""#).unwrap();
        assert!(matches!(
            probe_desktop_auth(Region::Cn),
            DesktopAuthProbe::Unreadable
        ));

        // 合法 JSON 但域不属于 CN → 同样按 Unreadable（本 region 读不出可用凭据）
        std::fs::write(
            &auth_path,
            r#"{"account":{"uid":"u1"},"auth":{"accessToken":"x"},"domain":"www.workbuddy.ai"}"#,
        )
        .unwrap();
        assert!(matches!(
            probe_desktop_auth(Region::Cn),
            DesktopAuthProbe::Unreadable
        ));

        // 合法且域匹配 → Found，uid 正确
        std::fs::write(
            &auth_path,
            r#"{"account":{"uid":"u1"},"auth":{"accessToken":"x"},"domain":"www.codebuddy.cn"}"#,
        )
        .unwrap();
        match probe_desktop_auth(Region::Cn) {
            DesktopAuthProbe::Found(auth) => assert_eq!(auth.uid, "u1"),
            _ => panic!("应判定为 Found"),
        }

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn frozen_uids_filter_states_and_scope() {
        let mut state = GuardFile::default();
        state.entries.insert(
            "wb:cn:a".into(),
            GuardEntry {
                state: STATE_DESKTOP.into(),
                since_ms: 0,
                reason: "t".into(),
                mirrored_at: 0,
                mirror_fp: String::new(),
                confirmed: true,
                online: true,
            },
        );
        state.entries.insert(
            "wb:cn:b".into(),
            GuardEntry {
                state: STATE_QUARANTINE.into(),
                since_ms: 0,
                reason: "t".into(),
                mirrored_at: 0,
                mirror_fp: String::new(),
                confirmed: true,
                online: true,
            },
        );
        state.entries.insert(
            "wb:cn:offline".into(),
            GuardEntry {
                state: STATE_DESKTOP.into(),
                since_ms: 0,
                reason: "t".into(),
                mirrored_at: 0,
                mirror_fp: String::new(),
                confirmed: true,
                online: false,
            },
        );
        state.entries.insert(
            "wb:global:c".into(),
            GuardEntry {
                state: STATE_DESKTOP.into(),
                since_ms: 0,
                reason: "t".into(),
                mirrored_at: 0,
                mirror_fp: String::new(),
                confirmed: true,
                online: true,
            },
        );
        let prefix = "wb:cn:";
        let uids: HashSet<String> = state
            .entries
            .iter()
            .filter(|(k, e)| k.starts_with(prefix) && entry_frozen(e))
            .map(|(k, _)| uid_from_entry_key(k).to_string())
            .collect();
        assert!(uids.contains("a") && uids.contains("b"));
        // 离线桌面归属仅标记、不冻结
        assert!(!uids.contains("offline"));
        assert!(!uids.contains("c"));

        // filter_active_accounts 的过滤谓词与 frozen 集合一致
        let frozen = uids;
        let accounts = vec![
            json!({"uid": "a", "id": "1"}),
            json!({"uid": "c", "id": "2"}),
            json!({"id": "3"}),
        ];
        let kept: Vec<Value> = accounts
            .into_iter()
            .filter(|acc| !frozen.contains(&account::get_str(acc, "uid").unwrap_or_default()))
            .collect();
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn client_image_matching_recognizes_desktop_app_and_ignores_helpers() {
        // CN：新版 5.13+ 主进程 WorkBuddy-app.exe、旧版 WorkBuddy.exe
        assert!(client_image_matches(Region::Cn, "WorkBuddy-app.exe"));
        assert!(client_image_matches(Region::Cn, "WorkBuddy.exe"));
        assert!(client_image_matches(Region::Cn, "\"workbuddy-app\""));
        // 插件子进程 / BS 自身 / IDE 都不算桌面客户端在线
        assert!(!client_image_matches(Region::Cn, "workbuddy-cu.exe"));
        assert!(!client_image_matches(Region::Cn, "workbuddy-cua.exe"));
        assert!(!client_image_matches(Region::Cn, "buddy-switch-rust.exe"));
        assert!(!client_image_matches(Region::Cn, "CodeBuddy.exe"));
        assert!(!client_image_matches(Region::Cn, "WorkBuddyAI.exe"));
        // Global：WorkBuddyAI(.exe) / WorkBuddy AI(.exe) 及其 -app 变体
        assert!(client_image_matches(Region::Global, "WorkBuddyAI.exe"));
        assert!(client_image_matches(Region::Global, "WorkBuddy AI.exe"));
        assert!(client_image_matches(Region::Global, "WorkBuddy AI-app.exe"));
        assert!(!client_image_matches(Region::Global, "WorkBuddy-app.exe"));
    }

    #[test]
    fn entry_frozen_requires_desktop_online_or_quarantine() {
        let mut e = GuardEntry {
            state: STATE_DESKTOP.into(),
            since_ms: 0,
            reason: String::new(),
            mirrored_at: 0,
            mirror_fp: String::new(),
            confirmed: true,
            online: true,
        };
        assert!(entry_frozen(&e));
        // 客户端离线：只是标记，不冻结
        e.online = false;
        assert!(!entry_frozen(&e));
        // 人工隔离始终冻结
        e.state = STATE_QUARANTINE.into();
        assert!(entry_frozen(&e));
        // 默认 bs 记录（理论上不落盘）不冻结
        e.state = STATE_BS.into();
        e.online = true;
        assert!(!entry_frozen(&e));
    }

    #[test]
    fn account_guard_state_labels_conflict_states() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-guard-state-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);

        let make_entry = |state: &str, online: bool| GuardEntry {
            state: state.into(),
            since_ms: 0,
            reason: "t".into(),
            mirrored_at: 0,
            mirror_fp: String::new(),
            confirmed: true,
            online,
        };
        let mut state = GuardFile::default();
        state
            .entries
            .insert("wb:cn:frozen".into(), make_entry(STATE_DESKTOP, true));
        state
            .entries
            .insert("wb:cn:offline".into(), make_entry(STATE_DESKTOP, false));
        state
            .entries
            .insert("wb:cn:quarantined".into(), make_entry(STATE_QUARANTINE, true));
        write_guard_at(&guard_file_path(), &state).unwrap();

        assert_eq!(account_guard_state(Region::Cn, "frozen"), Some("desktop"));
        assert_eq!(
            account_guard_state(Region::Cn, "quarantined"),
            Some("quarantine")
        );
        // 客户端离线只是归属标记，不算冻结 → 不打冲突标、继续参与账号池
        assert_eq!(account_guard_state(Region::Cn, "offline"), None);
        // 未知账号 / 空 uid / 跨 region → 无标记
        assert_eq!(account_guard_state(Region::Cn, "nobody"), None);
        assert_eq!(account_guard_state(Region::Cn, ""), None);
        assert_eq!(account_guard_state(Region::Global, "frozen"), None);

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 网关默认保留桌面号：客户端离线也排除；隔离号仍按旧口径排除但标记不同。
    ///
    /// 可证伪：把 `merge_into_exclusions` 改回 `frozen_uids_live` ⇒ 离线桌面号不出现；
    /// 把 `desktop_owned_uids_from_state` 的 state 过滤去掉 ⇒ 隔离号会被误标成桌面号。
    #[test]
    fn gateway_reservation_includes_offline_desktop_owner() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-gateway-reserve-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);
        let make = |state: &str, online: bool| GuardEntry {
            state: state.into(),
            since_ms: 0,
            reason: "t".into(),
            mirrored_at: 0,
            mirror_fp: String::new(),
            confirmed: true,
            online,
        };
        let mut state = GuardFile::default();
        state
            .entries
            .insert("wb:cn:u-offline".into(), make(STATE_DESKTOP, false));
        state
            .entries
            .insert("wb:cn:u-quarantine".into(), make(STATE_QUARANTINE, true));
        write_guard_at(&guard_file_path(), &state).unwrap();

        let mut exclusions = BTreeMap::new();
        merge_into_exclusions(Region::Cn, &mut exclusions);
        assert_eq!(
            exclusions.get("u-offline").map(String::as_str),
            Some("desktop current account (reserved)"),
            "客户端离线仍应把桌面当前账号排除出网关池"
        );
        assert!(desktop_owned_uids_from_state(Region::Cn).contains("u-offline"));
        assert!(!desktop_owned_uids_from_state(Region::Cn).contains("u-quarantine"));
        assert!(!desktop_owned_uids_from_state(Region::Global).contains("u-offline"));
        assert_eq!(
            exclusions.get("u-quarantine").map(String::as_str),
            Some("desktop-guard (frozen)"),
            "隔离号也应排除，但不能冒充桌面当前账号"
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn probe_prefers_primary_path_over_legacy_residue() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-primary-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);

        let candidates = auth_file::auth_candidates_for(Region::Cn);
        let primary = candidates[0].clone();
        let legacy = candidates[1].clone();
        std::fs::create_dir_all(primary.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        // 旧残留文件存在且 mtime 更新：主路径存在时必须只认主路径
        std::fs::write(
            &legacy,
            r#"{"account":{"uid":"old"},"auth":{"accessToken":"x"},"domain":"www.codebuddy.cn"}"#,
        )
        .unwrap();
        std::fs::write(
            &primary,
            r#"{"account":{"uid":"new"},"auth":{"accessToken":"y"},"domain":"www.codebuddy.cn"}"#,
        )
        .unwrap();
        match probe_desktop_auth(Region::Cn) {
            DesktopAuthProbe::Found(auth) => assert_eq!(auth.uid, "new"),
            _ => panic!("应读取主路径账号"),
        }
        // 主路径损坏时不回退旧残留（视为 Unreadable，保留原归属）
        std::fs::write(&primary, r#"{"account":{"uid":"new""#).unwrap();
        assert!(matches!(
            probe_desktop_auth(Region::Cn),
            DesktopAuthProbe::Unreadable
        ));

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fingerprint_tracks_auth_rotation_only() {
        let a = json!({"auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1}});
        let rotated =
            json!({"auth": {"accessToken": "at2", "refreshToken": "rt2", "expiresAt": 2}});
        let same_with_other_fields = json!({
            "auth": {"accessToken": "at1", "refreshToken": "rt1", "expiresAt": 1},
            "account": {"uid": "whatever"},
            "allAccounts": [{"uid": "whatever"}]
        });
        assert_eq!(
            desktop_auth_fingerprint(&a),
            desktop_auth_fingerprint(&same_with_other_fields)
        );
        assert_ne!(
            desktop_auth_fingerprint(&a),
            desktop_auth_fingerprint(&rotated)
        );
    }

    #[test]
    fn sync_back_skips_when_client_generation_is_newer() {
        let ours = json!({"uid": "u1", "expiresAt": 1_000i64});
        let older_client = json!({"auth": {"expiresAt": 900i64}});
        let newer_client = json!({"auth": {"expiresAt": 2_000i64}});
        let no_expiry = json!({"auth": {}});
        assert!(!client_generation_is_newer(&ours, &older_client));
        assert!(client_generation_is_newer(&ours, &newer_client));
        assert!(!client_generation_is_newer(&ours, &no_expiry));
        // 字符串秒/毫秒同口径可比较
        let ours_str = json!({"expiresAt": "1000"});
        let client_num = json!({"auth": {"expiresAt": 1500}});
        assert!(client_generation_is_newer(&ours_str, &client_num));
    }

    #[test]
    fn mirror_never_overwrites_plaintext_with_undecryptable_envelope() {
        let dir = std::env::temp_dir().join(format!(
            "bs-desktop-mirror-envelope-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = crate::modules::config::HomeOverrideGuard::set(&dir);

        let existing = json!({
            "id": "id-1",
            "uid": "u-env",
            "nickname": "tester",
            "domain": "www.workbuddy.cn",
            "access_token": "PLAIN_AT",
            "refresh_token": "PLAIN_RT",
            "token_type": "Bearer",
            "expiresAt": 1
        });
        account::save_accounts_for(Region::Cn, &vec![existing]).unwrap();

        // 桌面认证里是信封（且是无法解析的假信封 ⇒ 解锁必然失败，不会起子进程）。
        let root = json!({
            "account": {"uid": "u-env", "nickname": "tester"},
            "auth": {
                "accessToken": {"$wbEncrypted": 1, "envelope": "not-a-valid-envelope"},
                "refreshToken": {"$wbEncrypted": 1, "envelope": "not-a-valid-envelope"},
                "tokenType": "Bearer",
                "domain": "www.workbuddy.cn",
                "expiresAt": 999,
                "refreshExpiresAt": 1000
            }
        });
        let _ = mirror_desktop_account_locked(Region::Cn, "u-env", &root);

        let accounts = account::load_accounts_for(Region::Cn);
        let acc = accounts
            .iter()
            .find(|a| account::get_str(a, "uid").as_deref() == Some("u-env"))
            .expect("账号仍在");
        // 核心不变量：账号库里的凭据绝不能变成信封（否则签到/积分永久报「加密信封态」）。
        assert_eq!(
            acc.get("access_token").and_then(Value::as_str),
            Some("PLAIN_AT")
        );
        assert_eq!(
            acc.get("refresh_token").and_then(Value::as_str),
            Some("PLAIN_RT")
        );
        assert!(!account::is_envelope(acc, "access_token"));
        // 过期时间等元数据仍可镜像。
        assert_eq!(acc.get("expiresAt").and_then(Value::as_i64), Some(999));

        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }
}
