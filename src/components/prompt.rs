//! macOS 风格的应用内确认弹窗（`Window::prompt` 的渲染器）。
//!
//! # 为什么不直接用平台原生 NSAlert
//!
//! 新版 macOS 把 sheet 改成居中悬浮显示，正好落在窗口正中间；而 Apple
//! HIG（Dialogs / Window Positions）要求与当前窗口相关的对话框水平居中、
//! 顶部留出约 1/5 的窗口高度——macOS 上 Terminal / iTerm2 的确认弹窗也是
//! 这个位置。GPUI 暴露的 macOS `Window::prompt` 固定调用
//! `beginSheetModalForWindow`，无法控制落点。
//!
//! 因此这里通过 `App::set_prompt_builder` 接管 `Window::prompt`：
//! - 视觉对齐 macOS alert：材质卡片、语义图标块、标题 + 说明、右侧默认按钮；
//! - 位置按 HIG 放在窗口偏上方（[`PROMPT_TOP_FRACTION`]）；
//! - 键盘行为保持确认/取消语义：Return 触发默认按钮，Escape 触发取消按钮；
//! - 仍返回 GPUI 的 `PromptHandle` / `PromptResponse`，调用方代码无需改动。

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, BoxShadow, ClickEvent, Context,
    EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, PromptButton, PromptHandle, PromptLevel, PromptResponse, Render,
    RenderablePromptHandle, SharedString, Styled, Window, actions, deferred, div, point, px,
    relative, svg,
};

use crate::assets::Icon;
use crate::components::animation::easing;
use crate::components::button::{Button, ButtonVariants, Sizable, Size as ButtonSize};
use crate::sidebar_view::style::{border_color, glass_bg};
use crate::theme::ActiveTheme;

const CONTEXT: &str = "MacosPrompt";

/// HIG：对话框顶部保留约 1/5 窗口高度（垂直方向 20% 处）。
pub const PROMPT_TOP_FRACTION: f32 = 0.20;
/// 极矮窗口下的最小顶部留白，避免弹窗贴住标题栏/交通灯。
const PROMPT_TOP_MIN_PX: f32 = 56.0;

const PROMPT_ENTER_MS: u64 = 220;
const PROMPT_SLIDE_PX: f32 = 12.0;

actions!(macos_prompt, [Confirm, Cancel, SelectLeft, SelectRight]);

pub fn init(cx: &mut App) {
    crate::keymap::bind(
        cx,
        [
            crate::keymap::binding("enter", Confirm, Some(CONTEXT), cx),
            crate::keymap::binding("space", Confirm, Some(CONTEXT), cx),
            crate::keymap::binding("escape", Cancel, Some(CONTEXT), cx),
            crate::keymap::binding("left", SelectLeft, Some(CONTEXT), cx),
            crate::keymap::binding("right", SelectRight, Some(CONTEXT), cx),
        ],
    );
    cx.set_prompt_builder(macos_prompt_renderer);
}

/// 计算弹窗顶部留白：按 HIG 取视口高度的 1/5，并保证最小安全距离。
pub fn prompt_top_offset(viewport_height: Pixels) -> Pixels {
    (viewport_height * PROMPT_TOP_FRACTION).max(px(PROMPT_TOP_MIN_PX))
}

/// `Window::prompt` 的自定义渲染入口。
pub fn macos_prompt_renderer(
    level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    actions: &[PromptButton],
    handle: PromptHandle,
    window: &mut Window,
    cx: &mut App,
) -> RenderablePromptHandle {
    let actions = actions.to_vec();
    let selected = default_button_index(&actions).unwrap_or(0);
    let view = cx.new(|cx| MacosPrompt {
        level,
        message: message.to_string().into(),
        detail: detail.map(|text| SharedString::from(text.to_string())),
        actions,
        selected,
        focus: cx.focus_handle(),
    });
    handle.with_view(view, window, cx)
}

pub struct MacosPrompt {
    level: PromptLevel,
    message: SharedString,
    detail: Option<SharedString>,
    actions: Vec<PromptButton>,
    /// 当前键盘选中的按钮（按 actions 原始索引；初始为默认按钮）。
    selected: usize,
    focus: FocusHandle,
}

impl MacosPrompt {
    fn cancel_button_index(&self) -> Option<usize> {
        cancel_button_index(&self.actions)
    }

    fn selected_index(&self) -> Option<usize> {
        (!self.actions.is_empty()).then(|| self.selected.min(self.actions.len() - 1))
    }

    fn respond(&mut self, index: usize, cx: &mut Context<Self>) {
        cx.emit(PromptResponse(index));
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.selected_index() {
            self.respond(index, cx);
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.cancel_button_index() {
            self.respond(index, cx);
        }
    }

    /// 左右方向键在按钮间循环。按钮视觉顺序是 actions 的反序（默认按钮
    /// 在最右、取消在最左），所以「左」对应原始索引增大。
    fn select_left(&mut self, cx: &mut Context<Self>) {
        if self.actions.len() <= 1 {
            return;
        }
        let current = self.selected.min(self.actions.len() - 1);
        self.selected = if current + 1 < self.actions.len() {
            current + 1
        } else {
            0
        };
        cx.notify();
    }

    fn select_right(&mut self, cx: &mut Context<Self>) {
        if self.actions.len() <= 1 {
            return;
        }
        let current = self.selected.min(self.actions.len() - 1);
        self.selected = if current > 0 {
            current - 1
        } else {
            self.actions.len() - 1
        };
        cx.notify();
    }
}

/// 默认按钮：第一个非取消项；若全是取消按钮（异常调用）退回第一项。
fn default_button_index(actions: &[PromptButton]) -> Option<usize> {
    actions
        .iter()
        .position(|action| !is_cancel_action(action))
        .or_else(|| (!actions.is_empty()).then_some(0))
}

/// 取消按钮：优先显式 `Cancel` / 中文「取消」，否则单按钮提示也允许 Esc 关闭。
fn cancel_button_index(actions: &[PromptButton]) -> Option<usize> {
    actions
        .iter()
        .rposition(is_cancel_action)
        .or_else(|| (actions.len() == 1).then_some(0))
}

fn is_cancel_action(action: &PromptButton) -> bool {
    if action.is_cancel() {
        return true;
    }
    let label = action.label().trim();
    label == "取消" || label.eq_ignore_ascii_case("cancel")
}

impl EventEmitter<PromptResponse> for MacosPrompt {}

impl Focusable for MacosPrompt {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for MacosPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let accent = match self.level {
            PromptLevel::Info => ui.accent,
            PromptLevel::Warning => ui.warning,
            PromptLevel::Critical => ui.error,
        };
        let icon = match self.level {
            PromptLevel::Info => Icon::Bell,
            PromptLevel::Warning => Icon::Warning,
            PromptLevel::Critical => Icon::XmarkCircleFill,
        };

        let viewport = window.viewport_size();
        let top = prompt_top_offset(viewport.height);
        let default_index = default_button_index(&self.actions);
        let selected_index = self.selected_index();

        let mut buttons = Vec::with_capacity(self.actions.len());
        // HIG：默认按钮在行尾（最右），取消/次要按钮在左侧；调用方按
        // 「主操作、次操作、取消」传 actions，所以渲染时反序。
        for (index, action) in self.actions.iter().enumerate().rev() {
            let label = action.label().clone();
            let is_default = Some(index) == default_index;
            let is_selected = Some(index) == selected_index;
            let button = Button::new(("macos-prompt-button", index))
                .label(label)
                .with_size(ButtonSize::Small)
                .rounded(px(8.0))
                .height(px(28.0))
                .px(px(14.0))
                // 不让 Tab 把焦点带到窗口底下的控件；按钮选择由本弹窗的
                // 左右方向键 + Enter/Space 负责。
                .tab_stop(false)
                .when(is_default, |button| button.primary())
                .when(!is_default, |button| button.secondary())
                .on_click(
                    cx.listener(move |this: &mut Self, _: &ClickEvent, _window, cx| {
                        this.respond(index, cx);
                        cx.stop_propagation();
                    }),
                );
            if is_selected {
                buttons.push(
                    div()
                        .rounded(px(10.0))
                        .shadow(vec![BoxShadow {
                            color: ui.accent.opacity(0.55),
                            offset: point(px(0.0), px(0.0)),
                            blur_radius: px(0.0),
                            spread_radius: px(2.0),
                            inset: false,
                        }])
                        .child(button)
                        .into_any_element(),
                );
            } else {
                buttons.push(button.into_any_element());
            }
        }

        let panel = div()
            .id("macos-prompt-panel")
            .flex()
            .flex_col()
            .gap(px(18.0))
            .w(px(420.0))
            .max_w(viewport.width * 0.9)
            .p(px(22.0))
            .rounded(px(14.0))
            .bg(glass_bg(ui, is_dark))
            .border_1()
            .border_color(border_color(ui, is_dark))
            .shadow(ui.liquid_glass_shadows(is_dark, false))
            .text_color(ui.text)
            .occlude()
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(14.0))
                    .child(
                        div()
                            .flex_none()
                            .size(px(42.0))
                            .rounded(px(10.0))
                            .bg(accent.opacity(if is_dark { 0.18 } else { 0.12 }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(svg().size(px(22.0)).text_color(accent).path(icon.path())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_height(relative(1.35))
                                    .child(self.message.clone()),
                            )
                            .when_some(self.detail.clone(), |this, detail| {
                                this.child(
                                    div()
                                        .text_size(px(12.5))
                                        .line_height(relative(1.45))
                                        .text_color(ui.text_muted)
                                        .child(detail),
                                )
                            }),
                    ),
            )
            .child(div().flex().justify_end().gap(px(8.0)).children(buttons));

        let backdrop = ui
            .overlay_background
            .opacity(if is_dark { 0.35 } else { 0.25 });
        let panel = panel.with_animation(
            ("macos-prompt-panel-anim", 0u64),
            Animation::new(Duration::from_millis(PROMPT_ENTER_MS)).with_easing(gpui::linear),
            move |this, t| {
                let progress = easing::macos_enter()(t.clamp(0.0, 1.0));
                this.top(px(-PROMPT_SLIDE_PX * (1.0 - progress)))
                    .opacity(progress)
            },
        );

        deferred(
            div()
                .id("macos-prompt-overlay")
                .track_focus(&self.focus)
                .key_context(CONTEXT)
                .on_action(cx.listener(|this: &mut Self, _: &Confirm, _window, cx| {
                    this.confirm(cx);
                }))
                .on_action(cx.listener(|this: &mut Self, _: &Cancel, _window, cx| {
                    this.cancel(cx);
                }))
                .on_action(cx.listener(|this: &mut Self, _: &SelectLeft, _window, cx| {
                    this.select_left(cx);
                }))
                .on_action(
                    cx.listener(|this: &mut Self, _: &SelectRight, _window, cx| {
                        this.select_right(cx);
                    }),
                )
                .absolute()
                .inset_0()
                .size_full()
                .flex()
                .justify_center()
                .items_start()
                .pt(top)
                .occlude()
                .child(
                    div()
                        .id("macos-prompt-backdrop")
                        .absolute()
                        .inset_0()
                        .size_full()
                        .bg(backdrop)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
                )
                .child(panel),
        )
        .with_priority(200)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_position_follows_hig_upper_area() {
        // HIG：顶部留约 1/5 窗口高度，不能落在窗口垂直正中。
        let height = px(900.0);
        let top = prompt_top_offset(height);
        assert_eq!(top, px(180.0));
        assert!(top < height / 2.0);

        // 极矮窗口仍保留最小安全距离。
        assert_eq!(prompt_top_offset(px(120.0)), px(PROMPT_TOP_MIN_PX));
    }

    #[test]
    fn default_and_cancel_button_indices_match_alert_order() {
        let actions = vec![
            PromptButton::new("保存"),
            PromptButton::new("不保存"),
            PromptButton::new("取消"),
        ];
        assert_eq!(default_button_index(&actions), Some(0));
        assert_eq!(cancel_button_index(&actions), Some(2));

        let single = vec![PromptButton::new("知道了")];
        assert_eq!(default_button_index(&single), Some(0));
        assert_eq!(cancel_button_index(&single), Some(0));
    }
}
