use gpui::prelude::*;
use gpui::{App, Context, Entity, FocusHandle, IntoElement, Render, Window, div, px};

use crate::assets::Icon;
use crate::components::input::InputState;
use crate::settings_view::controls::{
    macos_input, macos_primary_button, macos_secondary_button, row_divider, settings_card,
    settings_form_row,
};
use crate::theme::ActiveTheme;

pub enum FolderDialogMode {
    Create,
    Rename { old_name: String },
}

/// 取消回调：不接收任何输入，只做副作用（关窗/清状态）。
type CancelCallback = Box<dyn Fn(&mut App) + 'static>;

/// 确认回调：接收用户输入的名字。
type ConfirmCallback = Box<dyn Fn(String, &mut App) + 'static>;

pub struct FolderNameDialog {
    focus_handle: FocusHandle,
    input: Entity<InputState>,
    mode: FolderDialogMode,
    error_message: Option<String>,
    /// 点「取消」或按 Esc 时的回调。
    on_cancel: Option<CancelCallback>,
    /// 点「确定」时的回调，参数是最终文件夹名。
    on_confirm: Option<ConfirmCallback>,
}

impl FolderNameDialog {
    pub fn new(window: &mut Window, cx: &mut App, mode: FolderDialogMode) -> Entity<Self> {
        cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            let (placeholder, initial) = match &mode {
                FolderDialogMode::Create => ("文件夹名称".to_string(), String::new()),
                FolderDialogMode::Rename { old_name } => (old_name.clone(), old_name.clone()),
            };
            let input = cx.new(|cx| {
                let mut state = InputState::new(window, cx)
                    .placeholder(placeholder)
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5));
                if !initial.is_empty() {
                    state.set_text(&initial, cx);
                    state.selected_range = (0..initial.len()).into();
                }
                state
            });
            // auto focus handled by track_focus in render
            Self {
                focus_handle,
                input,
                mode,
                error_message: None,
                on_cancel: None,
                on_confirm: None,
            }
        })
    }

    pub fn on_cancel<F>(&mut self, cb: F)
    where
        F: Fn(&mut App) + 'static,
    {
        self.on_cancel = Some(Box::new(cb));
    }

    pub fn on_confirm<F>(&mut self, cb: F)
    where
        F: Fn(String, &mut App) + 'static,
    {
        self.on_confirm = Some(Box::new(cb));
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let trimmed = self.input.read(cx).value().trim().to_string();
        if trimmed.is_empty() {
            self.error_message = Some("文件夹名称不能为空".to_string());
            cx.notify();
            return;
        }
        if trimmed.chars().count() > 20 {
            self.error_message = Some("文件夹名称不能超过20字符".to_string());
            cx.notify();
            return;
        }
        self.error_message = None;
        if let Some(callback) = self.on_confirm.take() {
            callback(trimmed, cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(cb) = self.on_cancel.take() {
            cb(cx);
        }
    }

    pub fn set_error(&mut self, err: String, cx: &mut Context<Self>) {
        self.error_message = Some(err);
        cx.notify();
    }
}

crate::impl_focusable!(FolderNameDialog);

impl Render for FolderNameDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let title = match &self.mode {
            FolderDialogMode::Create => "新建文件夹",
            FolderDialogMode::Rename { .. } => "重命名文件夹",
        };
        let subtitle = match &self.mode {
            FolderDialogMode::Create => "用于归类远程主机（1–20 个字符）。",
            FolderDialogMode::Rename { .. } => "修改当前分组的显示名称。",
        };

        let header = div()
            .w_full()
            .px(px(16.0))
            .py(px(13.0))
            .border_b_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(11.0))
            .child(
                gpui::svg()
                    .size(px(24.0))
                    .path(Icon::Folder.path())
                    .text_color(theme.text)
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.5))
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
            );

        let body = div()
            .w_full()
            .px(px(16.0))
            .py(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(settings_card(
                vec![settings_form_row(
                    "名称",
                    macos_input(&self.input, window, cx, theme, is_dark),
                    theme,
                )],
                theme,
                is_dark,
            ))
            .when_some(self.error_message.clone(), |this, err| {
                this.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .bg(theme.error.opacity(if is_dark { 0.16 } else { 0.10 }))
                        .border_1()
                        .border_color(theme.error.opacity(0.32))
                        .text_size(px(11.5))
                        .text_color(theme.error)
                        .child(err),
                )
            });

        let footer = div()
            .w_full()
            .px(px(16.0))
            .py(px(11.0))
            .border_t_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(macos_secondary_button(
                "folder-cancel",
                "取消",
                theme,
                is_dark,
                cx.listener(|this, _, _, cx| this.cancel(cx)),
            ))
            .child(macos_primary_button(
                "folder-confirm",
                "确定",
                theme,
                cx.listener(|this, _, _, cx| this.confirm(cx)),
            ));

        div()
            .id("folder-dialog")
            .track_focus(&self.focus_handle)
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .child(footer)
    }
}
