use std::fs;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

use anyhow::anyhow;
use gpui::prelude::*;
use gpui::{
    App, Context, CursorStyle, Entity, EntityInputHandler, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, Render, ScrollEvent, ScrollHandle, UTF16Selection, Window, div, px,
};

use crate::assets::Icon;
use crate::components::callbacks::{OptionalAppCallback, OptionalStrAppCallback};
use crate::components::input::InputState;
use crate::settings_view::controls::{
    macos_destructive_button, macos_inline_accent_button, macos_input, macos_input_password,
    macos_primary_button, macos_secondary_button, macos_segmented, row_divider, settings_card,
    settings_form_row, settings_row, settings_section,
};
use crate::ssh::keychain::{
    KeychainItem, KeychainItemKind, KeychainKeyFlavor, KeychainStore, normalize_private_key_path,
    sibling_certificate_path,
};
use crate::theme::ActiveTheme;

pub struct MultilineTextArea {
    focus_handle: FocusHandle,
    text: String,
    placeholder: String,
    height: f32,
    scroll_handle: ScrollHandle,
    on_change: OptionalStrAppCallback,
    /// IME 组字区间（String 字节区间）：组字期间键盘输入被系统接管，
    /// 仅在 unmark 后恢复普通插入路径。
    marked_range: Option<std::ops::Range<usize>>,
}

impl MultilineTextArea {
    pub fn new(cx: &mut App) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            text: String::new(),
            placeholder: String::new(),
            height: 120.0,
            scroll_handle: ScrollHandle::new(),
            on_change: None,
            marked_range: None,
        }
    }

    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.text = text.into();
        if let Some(ref callback) = self.on_change {
            callback(&self.text, cx);
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.text.clear();
        if let Some(ref callback) = self.on_change {
            callback(&self.text, cx);
        }
        cx.notify();
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    fn append_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.text.push_str(text);
        if let Some(ref callback) = self.on_change {
            callback(&self.text, cx);
        }
        cx.notify();
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;

        if crate::keymap::is_secondary(&modifiers) && key.eq_ignore_ascii_case("v") {
            if let Some(clipboard) = cx.read_from_clipboard()
                && let Some(text) = clipboard.text()
            {
                self.append_text(&text, cx);
            }
            return;
        }

        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }

        match key {
            "backspace" => {
                self.text.pop();
                if let Some(ref callback) = self.on_change {
                    callback(&self.text, cx);
                }
                cx.notify();
            }
            "enter" | "return" => self.append_text("\n", cx),
            "space" => self.append_text(" ", cx),
            // 普通字符（含非 ASCII/IME 输入）统一走 EntityInputHandler 的
            // replace_text_in_range / replace_and_mark_text_in_range，
            // 避免双写与 IME 无法输入的问题。
            _ => {}
        }
    }
}

crate::impl_focusable!(MultilineTextArea);

/// UTF-16 坐标 → 字节坐标（组字区间换算用）。
/// 返回 None 表示坐标落在 surrogate pair 中间，按向上取整处理。
fn utf16_index_to_byte(text: &str, utf16_idx: usize) -> Option<usize> {
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units == utf16_idx {
            return Some(byte_idx);
        }
        units += ch.len_utf16();
    }
    (units == utf16_idx).then_some(text.len())
}

/// 简单的纯文本输入模型：光标永远在末尾，无选区编辑。
/// 实现该 trait 后键盘/IME 输入走 GPUI 的系统输入通道（含中文组字），
/// 修复此前 `key.len() == 1` 只接受 ASCII、IME 无法输入的问题。
impl EntityInputHandler for MultilineTextArea {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        // 光标在末尾（UTF-16 坐标）
        let utf16_len = self.text.encode_utf16().count();
        Some(UTF16Selection {
            range: utf16_len..utf16_len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        // GPUI 要求 UTF-16 坐标；文本无 surrogate 时与字节坐标一致，
        // 用前缀计数保准确。
        self.marked_range.as_ref().map(|r| {
            let prefix = self.text[..r.start].encode_utf16().count();
            let len = self.text[r.clone()].encode_utf16().count();
            prefix..prefix + len
        })
    }

    fn text_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        _adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // UTF-16 → 字节坐标换算
        let byte_start = utf16_index_to_byte(&self.text, range_utf16.start)?;
        let byte_end = utf16_index_to_byte(&self.text, range_utf16.end)?;
        Some(self.text[byte_start..byte_end].to_string())
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _bounds: gpui::Bounds<gpui::Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::Bounds<gpui::Pixels>> {
        // 简单模型不支持按区间定位光标矩形：返回 None，系统退化为不绘制
        // IME 组字候选窗口的精确定位（仍在输入面板附近弹出）。
        None
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<gpui::Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 确认插入：若存在组字区间则替换之（IME 提交），否则末尾追加。
        // 注意：提交发生在 replace_and_mark 建立的组字区间上时，系统可能
        // 不会先调 unmark，所以这里必须自行清除组字区间。
        match self.marked_range.take() {
            Some(range) => {
                self.text.replace_range(range, new_text);
                if let Some(ref callback) = self.on_change {
                    callback(&self.text, cx);
                }
                cx.notify();
            }
            None => self.append_text(new_text, cx),
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // IME 组字中：用组字文本替换当前组字区间（或末尾追加）
        let start = match self.marked_range.take() {
            Some(range) => range.start,
            None => self.text.len(),
        };
        self.text.replace_range(start..self.text.len(), new_text);
        let new_len = new_text.len();
        self.marked_range = Some(start..start + new_len);
        if let Some(ref callback) = self.on_change {
            callback(&self.text, cx);
        }
        cx.notify();
    }
}

impl Render for MultilineTextArea {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let is_focused = self.focus_handle.is_focused(window);
        let lines: Vec<String> = if self.text.is_empty() {
            vec![if is_focused {
                String::new()
            } else {
                self.placeholder.clone()
            }]
        } else {
            self.text.split('\n').map(|line| line.to_string()).collect()
        };

        let mut rendered_lines = lines;
        if is_focused && let Some(last) = rendered_lines.last_mut() {
            last.push('▏');
        }

        div()
            .id("keychain-private-key-textarea")
            .w_full()
            .h(px(self.height))
            .track_scroll(&self.scroll_handle)
            .track_focus(&self.focus_handle)
            .key_context("KeychainMultiline")
            .cursor(CursorStyle::IBeam)
            .rounded(px(12.0))
            .border_1()
            .border_color(if is_focused {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .bg(if is_dark {
                gpui::black().opacity(0.28)
            } else {
                gpui::black().opacity(0.055)
            })
            .px(px(11.0))
            .py(px(8.0))
            .overflow_y_scroll()
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }),
            )
            .on_scroll(cx.listener(|_, _event: &ScrollEvent, _window, cx| {
                cx.notify();
            }))
            .child(div().w_full().flex().flex_col().gap(px(2.0)).children(
                rendered_lines.into_iter().map(|line| {
                    div()
                        .text_size(px(12.0))
                        .text_color(if self.text.is_empty() && !is_focused {
                            theme.text_muted
                        } else {
                            theme.text
                        })
                        .child(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line
                        })
                        .into_any_element()
                }),
            ))
    }
}
pub struct KeychainEditor {
    focus_handle: FocusHandle,
    label_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    private_key_input: Entity<MultilineTextArea>,
    draft_kind: KeychainItemKind,
    editing_item_id: Option<String>,
    dropped_key_path: Option<PathBuf>,
    original_private_key_text: String,
    stored_passphrase: Option<String>,
    editing_key_flavor: KeychainKeyFlavor,
    editing_certificate_path: Option<PathBuf>,
    error_message: Option<String>,
    success_message: Option<String>,
    on_cancel: OptionalAppCallback,
    on_saved: OptionalAppCallback,
    on_deleted: OptionalAppCallback,
}

impl KeychainEditor {
    pub fn new(window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            focus_handle: cx.focus_handle(),
            label_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("添加标签…")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            }),
            username_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("root")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            }),
            password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("密码")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
                    .masked(true)
            }),
            private_key_input: cx
                .new(|cx| MultilineTextArea::new(cx).placeholder("私钥").height(104.0)),
            draft_kind: KeychainItemKind::Key,
            editing_item_id: None,
            dropped_key_path: None,
            original_private_key_text: String::new(),
            stored_passphrase: None,
            editing_key_flavor: KeychainKeyFlavor::Key,
            editing_certificate_path: None,
            error_message: None,
            success_message: None,
            on_cancel: None,
            on_saved: None,
            on_deleted: None,
        })
    }

    pub fn on_cancel<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_cancel = Some(Box::new(callback));
    }

    pub fn on_saved<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_saved = Some(Box::new(callback));
    }

    pub fn on_deleted<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_deleted = Some(Box::new(callback));
    }

    pub fn start_new_key(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        self.draft_kind = KeychainItemKind::Key;
        self.editing_key_flavor = KeychainKeyFlavor::Key;
        self.editing_certificate_path = None;
        cx.notify();
    }

    pub fn start_new_identity(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        self.draft_kind = KeychainItemKind::Identity;
        cx.notify();
    }

    pub fn load_item(&mut self, item: &KeychainItem, cx: &mut Context<Self>) {
        self.reset(cx);
        self.editing_item_id = Some(item.id.clone());
        self.draft_kind = item.kind.clone();
        self.editing_key_flavor = item.key_flavor;
        self.editing_certificate_path = item.certificate_path.clone();
        self.label_input
            .update(cx, |input, cx| input.set_text(&item.label, cx));

        match item.kind {
            KeychainItemKind::Identity => {
                self.username_input.update(cx, |input, cx| {
                    input.set_text(item.username.clone().unwrap_or_default(), cx);
                });
                let store = KeychainStore::load_or_default();
                let password = match store.get_password_secret(&item.id) {
                    Ok(Some(password)) => password,
                    Ok(None) => {
                        self.error_message = Some("该身份在系统钥匙串中没有存储密码。".to_string());
                        String::new()
                    }
                    Err(err) => {
                        self.error_message = Some(format!("读取系统钥匙串失败：{}", err));
                        String::new()
                    }
                };
                self.password_input
                    .update(cx, |input, cx| input.set_text(&password, cx));
            }
            KeychainItemKind::Key => {
                if let Some(path) = item.key_path.clone() {
                    self.load_key_bundle(path, item.certificate_path.clone(), cx);
                }
                let store = KeychainStore::load_or_default();
                self.stored_passphrase = store.get_key_passphrase_secret(&item.id).ok().flatten();
            }
        }

        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.editing_item_id = None;
        self.dropped_key_path = None;
        self.original_private_key_text.clear();
        self.stored_passphrase = None;
        self.editing_key_flavor = KeychainKeyFlavor::Key;
        self.editing_certificate_path = None;
        self.error_message = None;
        self.success_message = None;
        self.label_input.update(cx, |input, cx| input.clear(cx));
        self.username_input.update(cx, |input, cx| input.clear(cx));
        self.password_input.update(cx, |input, cx| input.clear(cx));
        self.private_key_input
            .update(cx, |input, cx| input.clear(cx));
    }

    fn load_key_bundle(
        &mut self,
        private_key_path: PathBuf,
        preferred_certificate_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.dropped_key_path = Some(private_key_path.clone());

        match fs::read_to_string(&private_key_path) {
            Ok(text) => {
                self.original_private_key_text = text.clone();
                self.private_key_input.update(cx, |input, cx| {
                    input.set_text(text, cx);
                });
            }
            Err(err) => {
                self.original_private_key_text.clear();
                self.private_key_input
                    .update(cx, |input, cx| input.clear(cx));
                self.error_message = Some(format!("读取私钥失败：{}", err));
            }
        }

        let certificate_path = preferred_certificate_path
            .or_else(|| sibling_certificate_path(&private_key_path).filter(|path| path.exists()));
        self.editing_certificate_path = certificate_path.clone();

        if self.label_input.read(cx).value().trim().is_empty()
            && let Some(file_name) = private_key_path.file_name()
        {
            self.label_input.update(cx, |input, cx| {
                input.set_text(file_name.to_string_lossy().to_string(), cx);
            });
        }
    }

    fn import_key_from_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            // osascript 的 `.output()` 会阻塞到用户关闭系统文件对话框——
            // 此前在 UI 线程同步调用，对话框期间整个界面假死（无法重绘/
            // 动画停摆）。移到后台线程执行，完成后回实体（与非 macOS 分支
            // 的 prompt_for_paths 异步模式一致）。
            let ssh_dir = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".ssh");
            let _ = window;
            cx.spawn_in(window, async move |this, cx| {
                let prompt = cx
                    .background_executor()
                    .spawn(async move { choose_file_with_osascript(&ssh_dir) })
                    .await;
                match prompt {
                    Ok(Some(path)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.start_new_key(cx);
                            match normalize_imported_key_path(path) {
                                Ok((private_key_path, certificate_path)) => {
                                    this.load_key_bundle(private_key_path, certificate_path, cx);
                                    cx.notify();
                                }
                                Err(err) => {
                                    this.error_message = Some(err.to_string());
                                    cx.notify();
                                }
                            }
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = this.update(cx, |this, cx| {
                            this.error_message = Some(err.to_string());
                            cx.notify();
                        });
                    }
                }
                anyhow::Ok(())
            })
            .detach();
        }

        #[cfg(not(target_os = "macos"))]
        {
            let picker = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("导入密钥文件".into()),
            });
            cx.spawn_in(window, async move |this, cx| {
                let Ok(result) = picker.await else {
                    return Ok(());
                };

                match result {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.first() {
                            let _ = this.update(cx, |this, cx| {
                                this.start_new_key(cx);
                                match normalize_imported_key_path(path.clone()) {
                                    Ok((private_key_path, certificate_path)) => {
                                        this.load_key_bundle(
                                            private_key_path,
                                            certificate_path,
                                            cx,
                                        );
                                    }
                                    Err(err) => {
                                        this.error_message = Some(err.to_string());
                                        cx.notify();
                                    }
                                }
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = this.update(cx, |this, cx| {
                            this.error_message = Some(err.to_string());
                            cx.notify();
                        });
                    }
                }
                anyhow::Ok(())
            })
            .detach();
        }
    }

    fn save_item(&mut self, cx: &mut Context<Self>) {
        let label = self.label_input.read(cx).value().to_string();
        let username = self.username_input.read(cx).value().to_string();
        let password = self.password_input.read(cx).value().to_string();
        let private_key_text = self.private_key_input.read(cx).text().to_string();

        self.error_message = None;
        self.success_message = None;

        if label.trim().is_empty() {
            self.error_message = Some("标签为必填项".to_string());
            cx.notify();
            return;
        }

        let mut store = KeychainStore::load_or_default();
        let result = match self.draft_kind {
            KeychainItemKind::Identity => {
                if password.trim().is_empty() {
                    Err(anyhow!("密码为必填项"))
                } else {
                    store.upsert_identity(
                        self.editing_item_id.as_deref(),
                        label.trim(),
                        (!username.trim().is_empty()).then_some(username.trim().to_string()),
                        password.trim(),
                    )
                }
            }
            KeychainItemKind::Key => {
                if private_key_text.trim().is_empty() {
                    Err(anyhow!("私钥为必填项"))
                } else {
                    match self.persist_private_key_text(label.trim(), &private_key_text) {
                        Ok(final_path) => store.upsert_key(
                            self.editing_item_id.as_deref(),
                            label.trim(),
                            final_path,
                            self.editing_certificate_path.clone(),
                            self.editing_key_flavor,
                            self.stored_passphrase.as_deref(),
                        ),
                        Err(err) => Err(err),
                    }
                }
            }
        };

        match result {
            Ok(_) => {
                self.success_message = Some("密钥链已更新".to_string());
                if let Some(ref callback) = self.on_saved {
                    callback(cx);
                }
            }
            Err(err) => {
                self.error_message = Some(err.to_string());
                cx.notify();
            }
        }
    }

    fn handle_cancel(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        if let Some(ref callback) = self.on_cancel {
            callback(cx);
        }
    }

    fn delete_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item_id) = self.editing_item_id.clone() else {
            return;
        };
        let label = self.label_input.read(cx).value().trim().to_string();
        let display_name = if label.is_empty() {
            "此项目".to_string()
        } else {
            label
        };
        let message = format!("确定要删除「{}」吗？此操作不可撤销。", display_name);
        let weak = cx.weak_entity();
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "确认删除钥匙串项目",
            Some(&message),
            &["删除", "取消"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if let Ok(0) = prompt.await
                && let Some(entity) = weak.upgrade()
            {
                entity.update(cx, |this, cx| {
                    let mut store = KeychainStore::load_or_default();
                    let _ = store.delete_item(&item_id);
                    this.reset(cx);
                    if let Some(ref cb) = this.on_deleted {
                        cb(cx);
                    } else if let Some(ref cb) = this.on_cancel {
                        cb(cx);
                    }
                });
            }
        })
        .detach();
    }

    fn persist_private_key_text(&self, label: &str, text: &str) -> anyhow::Result<PathBuf> {
        if let Some(existing_path) = self.dropped_key_path.clone()
            && self.original_private_key_text == text
        {
            return Ok(existing_path);
        }

        let file_path = managed_key_file_path(label, self.editing_item_id.as_deref())?;
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // 私钥必须 0600：同机其他用户不可读，ssh 也不再因权限过宽拒绝使用
        crate::ssh::keychain::write_secret_file(&file_path, text.as_bytes())?;
        Ok(file_path)
    }

    fn render_message(&self, cx: &App) -> Option<impl IntoElement> {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        if let Some(error) = &self.error_message {
            Some(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(theme.error.opacity(if is_dark { 0.16 } else { 0.10 }))
                    .border_1()
                    .border_color(theme.error.opacity(0.32))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.error)
                            .child(error.clone()),
                    )
                    .into_any_element(),
            )
        } else {
            self.success_message.as_ref().map(|success| {
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(theme.success.opacity(if is_dark { 0.16 } else { 0.10 }))
                    .border_1()
                    .border_color(theme.success.opacity(0.32))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.success)
                            .child(success.clone()),
                    )
                    .into_any_element()
            })
        }
    }
}

crate::impl_focusable!(KeychainEditor);

impl Render for KeychainEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let is_key = self.draft_kind == KeychainItemKind::Key;
        let is_editing = self.editing_item_id.is_some();
        let title = if is_editing {
            if is_key { "编辑密钥" } else { "编辑身份" }
        } else if is_key {
            "新建密钥"
        } else {
            "新建身份"
        };

        let subtitle = if is_key {
            "更改仅保存在本机。"
        } else {
            "密码安全加密存储于本机系统钥匙串。"
        };

        let entity = cx.entity();
        let header = div()
            .w_full()
            .px(px(16.0))
            .py(px(13.0))
            .border_b_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(11.0))
                    .min_w_0()
                    .child(
                        gpui::svg()
                            .size(px(24.0))
                            .path(Icon::KeyShield.path())
                            .text_color(theme.text)
                            .flex_none(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.text_muted)
                                    .child(subtitle),
                            ),
                    ),
            )
            .when(!is_editing, |this| {
                let active_kind = if is_key { "key" } else { "identity" };
                let entity = entity.clone();
                this.child(macos_segmented(
                    "keychain-draft-kind",
                    &[("key", "密钥"), ("identity", "身份")],
                    active_kind,
                    theme,
                    is_dark,
                    move |value, _window, cx| {
                        entity.update(cx, |this, cx| {
                            if value == "key" && this.draft_kind != KeychainItemKind::Key {
                                this.start_new_key(cx);
                            } else if value == "identity"
                                && this.draft_kind != KeychainItemKind::Identity
                            {
                                this.start_new_identity(cx);
                            }
                        });
                    },
                ))
            });

        let body = if is_key {
            let key_hint = self
                .dropped_key_path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| format!("已关联文件：{}", n.to_string_lossy()))
                .unwrap_or_else(|| "粘贴 PEM / OpenSSH 私钥，或从 ~/.ssh 导入".to_string());
            let key_header_row = settings_row(
                "私钥内容",
                Some(&key_hint),
                macos_inline_accent_button(
                    "import-key-btn",
                    "从文件导入…",
                    theme,
                    is_dark,
                    cx.listener(|this, _event, window, cx| {
                        this.import_key_from_file(window, cx);
                    }),
                ),
                theme,
            );
            let key_area_row = div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .child(self.private_key_input.clone())
                .into_any_element();

            div()
                .w_full()
                .px(px(16.0))
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .children(self.render_message(cx))
                .child(settings_section(
                    "基本信息",
                    settings_card(
                        vec![settings_form_row(
                            "标签",
                            macos_input(&self.label_input, window, cx, theme, is_dark),
                            theme,
                        )],
                        theme,
                        is_dark,
                    ),
                    theme,
                ))
                .child(settings_section(
                    "私钥",
                    settings_card(vec![key_header_row, key_area_row], theme, is_dark),
                    theme,
                ))
        } else {
            div()
                .w_full()
                .px(px(16.0))
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .children(self.render_message(cx))
                .child(settings_section(
                    "身份凭据",
                    settings_card(
                        vec![
                            settings_form_row(
                                "标签",
                                macos_input(&self.label_input, window, cx, theme, is_dark),
                                theme,
                            ),
                            settings_form_row(
                                "用户名",
                                macos_input(&self.username_input, window, cx, theme, is_dark),
                                theme,
                            ),
                            settings_form_row(
                                "密码",
                                macos_input_password(
                                    &self.password_input,
                                    window,
                                    cx,
                                    theme,
                                    is_dark,
                                ),
                                theme,
                            ),
                        ],
                        theme,
                        is_dark,
                    ),
                    theme,
                ))
        };

        let footer = div()
            .w_full()
            .mt_auto()
            .px(px(16.0))
            .py(px(11.0))
            .border_t_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(if is_editing {
                macos_destructive_button(
                    "delete-keychain-btn",
                    if is_key { "删除密钥…" } else { "删除身份…" },
                    theme,
                    is_dark,
                    cx.listener(|this, _event, window, cx| {
                        this.delete_current(window, cx);
                    }),
                )
            } else {
                div().into_any_element()
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(macos_secondary_button(
                        "cancel-btn",
                        "取消",
                        theme,
                        is_dark,
                        cx.listener(|this, _event, _window, cx| {
                            this.handle_cancel(cx);
                        }),
                    ))
                    .child(macos_primary_button(
                        "save-btn",
                        "保存",
                        theme,
                        cx.listener(|this, _event, _window, cx| {
                            this.save_item(cx);
                        }),
                    )),
            );

        div()
            .id("keychain-editor")
            .track_focus(&self.focus_handle)
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .child(footer)
    }
}

fn normalize_imported_key_path(path: PathBuf) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    normalize_private_key_path(&path)
}

fn managed_key_file_path(label: &str, existing_id: Option<&str>) -> anyhow::Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Failed to locate home directory"))?;
    let dir = home.join(".config").join("deepterm").join("keys");
    let stem = existing_id
        .map(sanitize_filename)
        .unwrap_or_else(|| sanitize_filename(label));
    Ok(dir.join(format!("{}.pem", stem)))
}

fn sanitize_filename(value: &str) -> String {
    let mut sanitized: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized = "key".to_string();
    }
    sanitized
}

#[cfg(target_os = "macos")]
fn choose_file_with_osascript(initial_dir: &std::path::Path) -> anyhow::Result<Option<PathBuf>> {
    // 关键安全修复：`initial_dir` 来自用户路径（如克隆仓的恶意目录名），
    // 不得仅转义双引号。AppleScript 双引号字符串中 `\` 与 `"` 均需转义，
    // 且换行/控制字符必须剔除，否则可跳出字符串字面量执行任意 AppleScript。
    // 注：此处经 `Command::args` 直接传参，不经过 shell，故无需处理 `$`、反引号；
    // 风险面仅为 AppleScript 字符串逃逸，已由下述转义覆盖。
    let raw = initial_dir.to_string_lossy();
    let mut dir = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\\' => dir.push_str("\\\\"),
            '"' => dir.push_str("\\\""),
            '\n' | '\r' => dir.push(' '),
            c if c.is_control() => continue,
            c => dir.push(c),
        }
    }
    let script = format!(
        "POSIX path of (choose file with prompt \"Import key file\" default location (POSIX file \"{}\"))",
        dir
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|err| anyhow!("Failed to open file picker: {}", err))?;

    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if path.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(path)))
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("User canceled") || stderr.contains("-128") {
            Ok(None)
        } else {
            Err(anyhow!("Failed to select key file: {}", stderr.trim()))
        }
    }
}
