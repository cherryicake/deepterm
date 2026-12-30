//! 应用版本更新检查与弹窗提示。
//!
//! # 工作流
//!
//! 1. **启动自动检查**：主窗口打开后延迟 3 秒在后台向 GitHub Releases API
//!    查询最新版本（受 `settings.json` 中的 `update.auto_check` 控制）；
//!    网络错误静默记日志，不打扰用户。发现新版本且未被「跳过此版本」时，
//!    在活跃窗口上弹出 macOS 风格更新提示。
//! 2. **手动检查**：
//!    - macOS 顶部菜单「DeepTerm → 检查更新…」：有新版本弹更新提示，
//!      已是最新或检查失败同样给出弹窗反馈；
//!    - 设置页「通用 → 软件更新 → 检查更新」：行内实时展示检查中 / 已是最新 /
//!      发现新版本 / 失败状态，发现新版本时弹出更新提示。

use std::cmp::Ordering;
use std::io::Read;
use std::time::Duration;

use gpui::{AnyWindowHandle, App, AppContext as _, Entity, Global, PromptLevel, actions};
use serde::Deserialize;

use crate::AppWindow;
use crate::settings::{SettingsStore, UpdateContent};
use crate::settings_view::SettingsWindow;

actions!(app, [CheckForUpdates]);

/// 检查更新请求总超时。
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// GitHub Releases API 响应体读取上限（512 KiB）。
const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
/// 启动后延迟自动检查的时长，避免阻塞启动路径并确保主窗口已就绪。
const AUTO_CHECK_DELAY: Duration = Duration::from_secs(3);

/// 当前应用版本号（来自 Cargo.toml）。
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 仓库 Releases 页面兜底地址（从 `CARGO_PKG_REPOSITORY` 推导）。
pub fn releases_page_url() -> String {
    let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    format!("{repo}/releases")
}

/// 从 `CARGO_PKG_REPOSITORY` 推导 GitHub Releases Latest API 地址。
///
/// 例如 `Cargo.toml` 中的 `repository` 形如 `<scheme>://<host>/<owner>/<repo>`，
/// 推导为 `<scheme>://api.<host>/repos/<owner>/<repo>/releases/latest`。
pub fn latest_release_api_url() -> Option<String> {
    let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    let (scheme, rest) = repo.split_once("://")?;
    let (host, owner_repo) = rest.split_once('/')?;
    let owner_repo = owner_repo.trim_end_matches(".git").trim_matches('/');
    if host.is_empty() || owner_repo.is_empty() {
        return None;
    }
    Some(format!(
        "{scheme}://api.{host}/repos/{owner_repo}/releases/latest"
    ))
}

/// 触发更新检查的来源，决定「已是最新」与「失败」时的 UI 反馈方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckTrigger {
    /// 启动后的后台自动检查：仅在发现未跳过的新版本时弹窗。
    Auto,
    /// macOS 顶部菜单手动触发：无论结果如何均给出明确弹窗反馈。
    ManualMenu,
    /// 设置页手动触发：状态行内展示，发现新版本时弹窗。
    ManualSettings,
}

impl CheckTrigger {
    fn is_manual(self) -> bool {
        !matches!(self, Self::Auto)
    }
}

/// 远端最新发布版本信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 去掉 `v` 前缀后的纯版本号（如 `"0.2.0"`）。
    pub version: String,
    /// 原始 tag 名称（如 `"v0.2.0"`）。
    pub tag_name: String,
    /// Release 标题。
    pub name: String,
    /// GitHub Release 页面链接。
    pub html_url: String,
    /// 精简后的发布说明摘要。
    pub notes: String,
}

/// 更新检查器的当前状态，供设置页实时渲染。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate {
        checked_at: String,
    },
    UpdateAvailable(ReleaseInfo),
    Error(String),
}

/// 语义化版本号（SemVer 2.0.0 子集），用于比较本地与远端版本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreIdent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreIdent {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // SemVer 2.0.0 §11.4.3：纯数字标识符优先级低于含字母标识符。
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        // 丢弃 `+build` 元数据（SemVer 规定 build 元数据不参与版本优先级比较）。
        let without_build = without_v.split('+').next()?;
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre_str {
            Some(p) if !p.is_empty() => p
                .split('.')
                .map(|ident| match ident.parse::<u64>() {
                    Ok(n) => PreIdent::Numeric(n),
                    Err(_) => PreIdent::AlphaNumeric(ident.to_string()),
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // 正式版 > 预发布版
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 判断 `latest` 是否严格高于 `current`。
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    match (SemVer::parse(latest), SemVer::parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// 全局更新检查状态实体（通过 [`GlobalUpdateChecker`] 挂在 `App` 上）。
pub struct UpdateChecker {
    status: UpdateStatus,
    checking: bool,
    /// 若后台自动检查尚未返回时用户又手动点击了检查，升级结果反馈策略。
    pending_trigger: CheckTrigger,
    prompt_open: bool,
    /// 本次运行会话中用户点击「稍后提醒」的版本号。
    reminded_in_session: Option<String>,
}

impl Default for UpdateChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateChecker {
    pub fn new() -> Self {
        Self {
            status: UpdateStatus::Idle,
            checking: false,
            pending_trigger: CheckTrigger::Auto,
            prompt_open: false,
            reminded_in_session: None,
        }
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    pub fn is_checking(&self) -> bool {
        self.checking
    }
}

struct GlobalUpdateChecker(Entity<UpdateChecker>);
impl Global for GlobalUpdateChecker {}

/// 注册全局更新检查器（在 `deepterm::init` 中调用）。
pub fn init(cx: &mut App) {
    let entity = cx.new(|_| UpdateChecker::new());
    cx.set_global(GlobalUpdateChecker(entity));
}

/// 获取全局 `UpdateChecker` 实体（供设置页 `cx.observe` 实时刷新）。
pub fn global_checker(cx: &App) -> Option<Entity<UpdateChecker>> {
    cx.try_global::<GlobalUpdateChecker>()
        .map(|g| g.0.clone())
}

/// 启动后安排一次延迟自动更新检查（若设置中启用了自动检查）。
pub fn schedule_auto_check(cx: &mut App) {
    let auto_check = cx
        .try_global::<SettingsStore>()
        .and_then(|s| s.get::<UpdateContent>())
        .map(|u| u.auto_check)
        .unwrap_or(true);
    if !auto_check {
        log::debug!("已关闭启动自动检查更新");
        return;
    }

    cx.spawn(async move |cx| {
        cx.background_executor().timer(AUTO_CHECK_DELAY).await;
        cx.update(|cx| {
            check_for_updates(CheckTrigger::Auto, cx);
        });
    })
    .detach();
}

/// 触发一次更新检查。
pub fn check_for_updates(trigger: CheckTrigger, cx: &mut App) {
    let Some(checker) = global_checker(cx) else {
        log::warn!("UpdateChecker 尚未初始化，跳过更新检查");
        return;
    };

    let Some(api_url) = latest_release_api_url() else {
        let msg = "未配置有效的仓库地址，无法检查更新".to_string();
        checker.update(cx, |state, cx| {
            state.status = UpdateStatus::Error(msg.clone());
            cx.notify();
        });
        if trigger == CheckTrigger::ManualMenu {
            show_info_prompt("检查更新失败", msg, PromptLevel::Warning, cx);
        }
        return;
    };

    let already_checking = checker.update(cx, |state, cx| {
        if state.checking {
            // 若原本是静默自动检查、用户又手动触发了检查，升级为手动反馈级别。
            if trigger == CheckTrigger::ManualMenu
                || (trigger == CheckTrigger::ManualSettings
                    && state.pending_trigger == CheckTrigger::Auto)
            {
                state.pending_trigger = trigger;
            }
            return true;
        }
        state.checking = true;
        state.pending_trigger = trigger;
        state.status = UpdateStatus::Checking;
        cx.notify();
        false
    });

    if already_checking {
        return;
    }

    let current = current_version().to_string();

    cx.spawn(async move |cx| {
        let fetched = cx
            .background_executor()
            .spawn(async move { fetch_latest_release(&api_url) })
            .await;

        cx.update(|cx| {
            handle_check_result(&checker, fetched, &current, cx);
        });
    })
    .detach();
}

fn handle_check_result(
    checker: &Entity<UpdateChecker>,
    result: Result<ReleaseInfo, String>,
    current: &str,
    cx: &mut App,
) {
    let trigger = checker.read(cx).pending_trigger;
    let skipped_version = cx
        .try_global::<SettingsStore>()
        .and_then(|s| s.get::<UpdateContent>())
        .map(|u| u.skipped_version.clone())
        .unwrap_or_default();

    match result {
        Ok(release) if is_newer_version(&release.version, current) => {
            log::info!(
                "检测到新版本 DeepTerm v{}（当前 v{}）",
                release.version,
                current
            );
            let should_prompt = checker.update(cx, |state, cx| {
                state.checking = false;
                state.status = UpdateStatus::UpdateAvailable(release.clone());
                cx.notify();

                if trigger.is_manual() {
                    true
                } else {
                    let is_skipped = !skipped_version.is_empty()
                        && skipped_version.trim_start_matches(['v', 'V']) == release.version;
                    let is_reminded =
                        state.reminded_in_session.as_deref() == Some(release.version.as_str());
                    !is_skipped && !is_reminded
                }
            });

            if should_prompt {
                show_update_available_prompt(release, cx);
            }
        }
        Ok(release) => {
            log::debug!(
                "当前版本 v{} 已是最新（远端最新 v{}）",
                current,
                release.version
            );
            let checked_at = chrono::Local::now().format("%H:%M").to_string();
            checker.update(cx, |state, cx| {
                state.checking = false;
                state.status = UpdateStatus::UpToDate { checked_at };
                cx.notify();
            });
            if trigger == CheckTrigger::ManualMenu {
                show_info_prompt(
                    "当前已是最新版本",
                    format!("DeepTerm v{current} 已是最新版本。"),
                    PromptLevel::Info,
                    cx,
                );
            }
        }
        Err(err) => {
            if trigger.is_manual() {
                log::warn!("手动检查更新失败: {err}");
            } else {
                log::debug!("后台自动检查更新失败: {err}");
            }
            checker.update(cx, |state, cx| {
                state.checking = false;
                // 后台静默检查失败不覆盖之前已检出的状态或保持 Idle，避免在设置页留下无谓报错。
                if trigger.is_manual() {
                    state.status = UpdateStatus::Error(err.clone());
                } else if matches!(state.status, UpdateStatus::Checking) {
                    state.status = UpdateStatus::Idle;
                }
                cx.notify();
            });
            if trigger == CheckTrigger::ManualMenu {
                show_info_prompt(
                    "检查更新失败",
                    format!("无法获取最新版本信息：{err}\n\n请检查网络连接后重试。"),
                    PromptLevel::Warning,
                    cx,
                );
            }
        }
    }
}

/// 弹出「发现新版本」更新提示对话框（也供设置页「查看更新」按钮直接调用）。
pub fn show_update_available_prompt(info: ReleaseInfo, cx: &mut App) {
    let Some(checker) = global_checker(cx) else {
        return;
    };
    let already_open = checker.update(cx, |state, _| {
        if state.prompt_open {
            true
        } else {
            state.prompt_open = true;
            false
        }
    });
    if already_open {
        return;
    }

    let Some(target) = find_prompt_window(cx) else {
        checker.update(cx, |state, _| state.prompt_open = false);
        return;
    };

    let title = format!("发现新版本 DeepTerm v{}", info.version);
    let mut detail = format!(
        "当前版本：v{}  →  最新版本：v{}",
        current_version(),
        info.version
    );
    if !info.notes.is_empty() {
        detail.push_str("\n\n更新内容：\n");
        detail.push_str(&info.notes);
    }

    let url = info.html_url.clone();
    let version = info.version.clone();
    let checker_for_task = checker.clone();

    let rx = target.update(cx, |_view, window, cx| {
        window.activate_window();
        window.prompt(
            PromptLevel::Info,
            &title,
            Some(&detail),
            &["前往下载", "跳过此版本", "稍后提醒"],
            cx,
        )
    });

    match rx {
        Ok(receiver) => {
            cx.spawn(async move |cx| {
                let choice = receiver.await.ok();
                cx.update(|cx| {
                    checker_for_task.update(cx, |state, _| {
                        state.prompt_open = false;
                        if choice == Some(2) {
                            state.reminded_in_session = Some(version.clone());
                        }
                    });
                    match choice {
                        Some(0) => {
                            let url_to_open = url.clone();
                            std::thread::spawn(move || {
                                if let Err(err) = open::that(&url_to_open) {
                                    log::warn!("打开更新下载页面失败 ({url_to_open}): {err}");
                                }
                            });
                        }
                        Some(1) if cx.has_global::<SettingsStore>() => {
                            SettingsStore::update_user(cx, |c| {
                                c.update.skipped_version = version.clone();
                            });
                        }
                        _ => {}
                    }
                });
            })
            .detach();
        }
        Err(err) => {
            log::warn!("弹出更新提示窗口失败: {err}");
            checker.update(cx, |state, _| state.prompt_open = false);
        }
    }
}

fn show_info_prompt(title: &str, detail: String, level: PromptLevel, cx: &mut App) {
    let Some(target) = find_prompt_window(cx) else {
        return;
    };
    let title = title.to_string();
    let _ = target.update(cx, |_view, window, cx| {
        window.activate_window();
        let receiver = window.prompt(level, &title, Some(&detail), &["好"], cx);
        cx.spawn(async move |_| {
            let _ = receiver.await;
        })
        .detach();
    });
}

/// 选择用于承载更新弹窗的目标窗口：优先当前激活窗口，其次主窗口或设置窗口。
fn find_prompt_window(cx: &App) -> Option<AnyWindowHandle> {
    if let Some(active) = cx.active_window() {
        return Some(active);
    }
    for handle in cx.windows() {
        if handle.downcast::<AppWindow>().is_some() {
            return Some(handle);
        }
    }
    for handle in cx.windows() {
        if handle.downcast::<SettingsWindow>().is_some() {
            return Some(handle);
        }
    }
    cx.windows().into_iter().next()
}

// ============================== HTTP / JSON ==============================

#[derive(Deserialize)]
struct GithubReleasePayload {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
}

/// 向指定 GitHub Releases API 地址发起 GET 并解析最新版本信息。
pub(crate) fn fetch_latest_release(api_url: &str) -> Result<ReleaseInfo, String> {
    let user_agent = format!("DeepTerm/{}", current_version());
    let result = ureq::get(api_url)
        .header("User-Agent", &user_agent)
        .header("Accept", "application/vnd.github+json")
        .config()
        .timeout_global(Some(CHECK_TIMEOUT))
        .max_redirects(5)
        .build()
        .call();

    let mut response = match result {
        Ok(resp) => resp,
        Err(err) => return Err(format_ureq_error(&err)),
    };

    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }

    let mut body = String::new();
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES)
        .reader();
    reader
        .read_to_string(&mut body)
        .map_err(|e| format!("读取响应失败: {e}"))?;

    parse_github_release_json(&body)
}

fn parse_github_release_json(json: &str) -> Result<ReleaseInfo, String> {
    let payload: GithubReleasePayload =
        serde_json::from_str(json).map_err(|e| format!("解析版本信息失败: {e}"))?;
    if payload.draft {
        return Err("最新版本仍为草稿状态".to_string());
    }
    let tag_name = payload.tag_name.trim().to_string();
    let version = tag_name
        .strip_prefix('v')
        .or_else(|| tag_name.strip_prefix('V'))
        .unwrap_or(&tag_name)
        .to_string();
    if SemVer::parse(&version).is_none() {
        return Err(format!("无效的版本号: {tag_name}"));
    }
    let html_url = payload
        .html_url
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(releases_page_url);
    let name = payload
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| tag_name.clone());
    let notes = summarize_release_notes(payload.body.as_deref().unwrap_or(""));

    Ok(ReleaseInfo {
        version,
        tag_name,
        name,
        html_url,
        notes,
    })
}

/// 将 GitHub Release 正文裁剪为适合对话框阅读的精简摘要。
fn summarize_release_notes(body: &str) -> String {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 280;

    let mut lines = Vec::new();
    let mut total_chars = 0usize;
    let mut truncated = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // 跳过纯 Markdown 分隔线与 HTML 注释
        if line.starts_with("<!--") || line.chars().all(|c| c == '-' || c == '=' || c == '*') {
            continue;
        }
        let cleaned = line.trim_start_matches('#').trim();
        if cleaned.is_empty() {
            continue;
        }
        if lines.len() >= MAX_LINES {
            truncated = true;
            break;
        }
        let char_count = cleaned.chars().count();
        if total_chars + char_count > MAX_CHARS {
            let remaining = MAX_CHARS.saturating_sub(total_chars);
            if remaining > 12 {
                let prefix: String = cleaned.chars().take(remaining).collect();
                lines.push(format!("{prefix}…"));
            }
            truncated = true;
            break;
        }
        total_chars += char_count;
        lines.push(cleaned.to_string());
    }

    if truncated && lines.last().is_some_and(|l| !l.ends_with('…')) {
        lines.push("…".to_string());
    }
    lines.join("\n")
}

fn format_ureq_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::StatusCode(404) => "未找到已发布的版本 (HTTP 404)".to_string(),
        ureq::Error::StatusCode(403) => "请求受限，请稍后再试 (HTTP 403)".to_string(),
        ureq::Error::StatusCode(code) => format!("服务器返回 HTTP {code}"),
        ureq::Error::Timeout(_) => "连接超时".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_ordering() {
        assert!(is_newer_version("0.1.6", "0.1.5"));
        assert!(is_newer_version("v0.2.0", "0.1.5"));
        assert!(is_newer_version("1.0.0", "0.9.9"));
        assert!(!is_newer_version("0.1.5", "0.1.5"));
        assert!(!is_newer_version("0.1.4", "0.1.5"));
        // 正式版高于同号预发布版
        assert!(is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(is_newer_version("0.2.0-rc.2", "0.2.0-rc.1"));
        // build 元数据不影响比较
        assert!(!is_newer_version("0.1.5+build.42", "0.1.5"));
        // 非法版本号返回 false
        assert!(!is_newer_version("not-a-version", "0.1.5"));
    }

    #[test]
    fn latest_release_api_url_derives_from_cargo_repository() {
        let url = latest_release_api_url().expect("repository should produce API url");
        assert!(url.ends_with("/releases/latest"), "unexpected url: {url}");
        assert!(url.contains("/repos/"), "unexpected url: {url}");
    }

    #[test]
    fn parse_github_release_payload_extracts_fields_and_truncates_notes() {
        let fallback_url = releases_page_url();
        let json = format!(
            r###"{{
                "tag_name": "v0.2.0",
                "name": "DeepTerm v0.2.0",
                "html_url": "{fallback_url}/tag/v0.2.0",
                "body": "## 更新日志\n- 新增自动更新检查\n- 修复若干终端问题\n",
                "draft": false
            }}"###
        );
        let info = parse_github_release_json(&json).expect("should parse valid release");
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag_name, "v0.2.0");
        assert_eq!(info.html_url, format!("{fallback_url}/tag/v0.2.0"));
        assert!(info.notes.contains("新增自动更新检查"));
        assert!(info.notes.contains("修复若干终端问题"));
    }

    #[test]
    fn draft_release_is_rejected() {
        let json = r#"{ "tag_name": "v9.9.9", "draft": true }"#;
        assert!(parse_github_release_json(json).is_err());
    }

    /// 本地回环 HTTP 服务端到端测试：不依赖外网即可验证 HTTP 请求与解析链路。
    #[test]
    fn fetch_latest_release_over_loopback_http() {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let release_url = format!("http://{addr}/releases/tag/v9.8.7");
        let body = format!(
            r#"{{"tag_name":"v9.8.7","name":"v9.8.7","html_url":"{release_url}","body":"- Hello update"}}"#
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        });

        let url = format!("http://{addr}/releases/latest");
        let info = fetch_latest_release(&url).expect("loopback fetch should succeed");
        assert_eq!(info.version, "9.8.7");
        assert!(is_newer_version(&info.version, current_version()));
        assert_eq!(info.html_url, release_url);
        server.join().unwrap();

        // 404 错误应转换为友好提示
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        });
        let err = fetch_latest_release(&format!("http://{addr}/releases/latest")).unwrap_err();
        assert!(err.contains("404"), "unexpected error: {err}");
    }

    #[gpui::test]
    fn init_registers_global_update_checker(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx);
        });
        cx.update(|cx| {
            assert!(
                global_checker(cx).is_some(),
                "crate::init must register GlobalUpdateChecker"
            );
        });
    }
}
