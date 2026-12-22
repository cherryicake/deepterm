use std::sync::atomic::{AtomicU64, Ordering};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
    svg,
};

use crate::assets::Icon;
use crate::sidebar_view::style::{border_color, glass_bg};
use crate::theme::UiTheme;

/// 通知横幅：对齐 macOS 通知中心卡片——
/// 半透明材质底 + 细描边 + 柔和投影，左侧图标块，右侧标题/正文与关闭按钮。
///
/// 所有自绘通知（全局通知、终端里的错误/OSC 通知）都走这里，避免各处各画
/// 一套色彩风格；需要用户决策的弹窗走 `Window::prompt`，由
/// [`crate::components::prompt`] 渲染成 macOS 风格且按 HIG 偏上定位的 alert。
#[allow(clippy::too_many_arguments)]
pub fn notification_banner(
    id: impl Into<ElementId>,
    close_id: impl Into<ElementId>,
    ui: UiTheme,
    is_dark: bool,
    kind: NotificationKind,
    title: SharedString,
    message: SharedString,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    let (icon, accent) = match kind {
        NotificationKind::Error => (Icon::XmarkCircleFill, ui.error),
        NotificationKind::Warning => (Icon::EllipsisCircleFill, ui.warning),
        NotificationKind::Success => (Icon::PlusCircleFull, ui.success),
        NotificationKind::Info => (Icon::Bell, ui.text),
    };

    div()
        .id(id)
        .flex()
        .items_start()
        .gap(px(10.0))
        .w(px(360.0))
        .max_w(relative(1.0))
        .p(px(12.0))
        .rounded(px(14.0))
        .bg(glass_bg(ui, is_dark))
        .border_1()
        .border_color(border_color(ui, is_dark))
        .shadow(ui.liquid_glass_shadows(is_dark, false))
        .text_color(ui.text)
        .occlude()
        .child(
            div()
                .flex_none()
                .size(px(34.0))
                .rounded(px(8.0))
                .bg(accent.opacity(if is_dark { 0.18 } else { 0.12 }))
                .flex()
                .items_center()
                .justify_center()
                .child(svg().size(px(18.0)).text_color(accent).path(icon.path())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_height(relative(1.3))
                        .child(title),
                )
                .when(!message.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(12.0))
                            .line_height(relative(1.35))
                            .text_color(ui.text_muted)
                            .child(message),
                    )
                }),
        )
        .child(
            div()
                .id(close_id)
                .flex_none()
                .size(px(20.0))
                .rounded(px(10.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(ui.text.opacity(0.10)))
                .on_click(move |event, window, cx| on_dismiss(event, window, cx))
                .child(
                    svg()
                        .size(px(10.0))
                        .text_color(ui.text_muted)
                        .path(Icon::WindowClose.path()),
                ),
        )
        .into_any_element()
}

static NEXT_NOTIFICATION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotificationKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone)]
pub struct NotificationItem {
    pub id: u64,
    pub message: SharedString,
    pub kind: NotificationKind,
    pub hovered: bool,
}

/// Single-toast notification state. Only the latest item is kept.
pub struct NotificationManager {
    current: Option<NotificationItem>,
}

impl Default for NotificationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationManager {
    pub fn new() -> Self {
        Self { current: None }
    }

    /// Replace any existing toast with a new one. Returns the new notification id.
    pub fn add(&mut self, message: impl Into<SharedString>, kind: NotificationKind) -> u64 {
        let id = NEXT_NOTIFICATION_ID.fetch_add(1, Ordering::SeqCst);
        self.current = Some(NotificationItem {
            id,
            message: message.into(),
            kind,
            hovered: false,
        });
        id
    }

    pub fn dismiss(&mut self, id: u64) {
        if self.current.as_ref().is_some_and(|n| n.id == id) {
            self.current = None;
        }
    }

    pub fn current(&self) -> Option<&NotificationItem> {
        self.current.as_ref()
    }

    pub fn set_hovered(&mut self, id: u64, hovered: bool) {
        if let Some(item) = self.current.as_mut().filter(|n| n.id == id) {
            item.hovered = hovered;
        }
    }

    /// Returns whether the notification with `id` should auto-dismiss.
    /// Missing id means already dismissed.
    pub fn should_auto_dismiss(&self, id: u64) -> bool {
        match self.current.as_ref() {
            Some(item) if item.id == id => !item.hovered,
            _ => true,
        }
    }
}
