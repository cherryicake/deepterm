//! Title bar component for window management
//!
//! Supports Linux, Windows, and macOS with platform-specific window controls
//!
//! Layout: [TabBar][Draggable Area][Trailing Slot][Window Controls]
//!
//! 传输任务铃铛等业务内容通过 trailing 插槽挂载（见
//! [`crate::workspace::transfer_bell::TransferBellPanel`]），
//! 本组件只保留通用窗口管理布局。

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyView, Context, Decorations, ElementId, Entity, InteractiveElement, IntoElement, MouseButton,
    MouseMoveEvent, ParentElement, Pixels, Render, Subscription, TitlebarOptions, Window,
    WindowControlArea, div, px,
};

use super::tab_bar::{NewTabCallback, TabBar};
use super::workspace::Workspace;
use crate::assets::Icon;
use crate::components::tooltip::Tooltip;
use crate::theme::{ActiveTheme, UiTheme};

/// 标题栏高度（逻辑像素值，供托盘底部间距运算）。
pub const TITLE_BAR_HEIGHT_PX: f32 = 44.0;
pub const TITLE_BAR_HEIGHT: Pixels = px(TITLE_BAR_HEIGHT_PX);

#[cfg(target_os = "macos")]
const TITLE_BAR_LEFT_PADDING: Pixels = px(8.);

#[cfg(not(target_os = "macos"))]
const TITLE_BAR_LEFT_PADDING: Pixels = px(6.);

const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(400);

/// TitleBar used to customize the appearance of the title bar.
/// Layout: [TabBar][Draggable Area][Trailing Slot][Window Controls]
pub struct TitleBar {
    id: ElementId,
    last_click_time: Option<Instant>,
    tab_bar: Option<Entity<TabBar>>,
    /// 监听 `TabBar` 通知：胶囊菜单开关/选中态变化时要重渲染标题栏里的
    /// 浮层（菜单元素由标题栏渲染在覆盖终端主区的 relative 容器里）。
    _tab_bar_subscription: Option<Subscription>,
    /// 用于跟踪是否应该移动窗口（macOS 手动拖拽实现）
    should_move: bool,
    /// trailing 插槽：挂在拖拽区与窗口控制按钮之间的业务视图
    /// （例如传输任务铃铛面板）。
    trailing: Option<AnyView>,
    /// 覆盖 TitleBar 默认左侧内边距。
    /// 当编辑器打开时设为 `3px`，使终端 TabBar 与编辑器分割线保持 3px 间距。
    left_padding: Pixels,
}

impl TitleBar {
    /// Create a new TitleBar.
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            last_click_time: None,
            tab_bar: None,
            _tab_bar_subscription: None,
            should_move: false,
            trailing: None,
            left_padding: TITLE_BAR_LEFT_PADDING,
        }
    }

    /// 设置 TitleBar 左侧内边距覆盖值。用于在编辑器打开时精确控制
    /// 终端 TabBar 与编辑器分割线的间距。
    pub fn set_left_padding(&mut self, padding: Pixels) {
        self.left_padding = padding;
    }

    /// 重置 TitleBar 左侧内边距为平台默认值。
    pub fn reset_left_padding(&mut self) {
        self.left_padding = TITLE_BAR_LEFT_PADDING;
    }

    /// Create a new TitleBar with a TabBar.
    pub fn with_tab_bar(mut self, tab_bar: Entity<TabBar>, cx: &mut Context<Self>) -> Self {
        self._tab_bar_subscription = Some(cx.observe(&tab_bar, |_, _, cx| cx.notify()));
        self.tab_bar = Some(tab_bar);
        self
    }

    /// Create a new TitleBar with a trailing view (e.g. the transfer bell panel).
    pub fn with_trailing(mut self, view: impl Into<AnyView>) -> Self {
        self.trailing = Some(view.into());
        self
    }

    /// 切换 TitleBar 绑定的工作区（更新 TabBar 引用）。
    pub fn set_workspace(&mut self, workspace: Entity<Workspace>, cx: &mut Context<Self>) {
        let tab_bar = workspace.read(cx).tab_bar.clone();
        self._tab_bar_subscription = Some(cx.observe(&tab_bar, |_, _, cx| cx.notify()));
        self.tab_bar = Some(tab_bar);
        cx.notify();
    }

    /// 标题栏右侧固定的「新建标签」圆形按钮。
    ///
    /// 按钮放在 TabBar 之外：标签再多、托盘再窄或横向滚动，它都贴在
    /// 标题栏右侧；窗口控制按钮（Windows/Linux）仍在它右边。
    fn render_new_tab_button(theme: UiTheme, on_new_tab: NewTabCallback) -> gpui::AnyElement {
        let tooltip = if cfg!(target_os = "macos") {
            "新建标签页 ⌘T"
        } else {
            "新建标签页 Ctrl+T"
        };
        let right_margin = if cfg!(target_os = "macos") { 8.0 } else { 6.0 };
        div()
            .id("tm-new")
            .debug_selector(|| "titlebar-new-tab".into())
            .flex_none()
            .size(px(32.0))
            .mr(px(right_margin))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .hover(move |style| style.bg(theme.title_bar_hover))
            .tooltip(Tooltip::text(tooltip))
            .child(
                gpui::svg()
                    .size(px(14.0))
                    .text_color(theme.text)
                    .path(Icon::Plus.path()),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_event, window, cx| {
                cx.stop_propagation();
                on_new_tab(window, cx);
            })
            .into_any_element()
    }

    /// Returns the default title bar options for compatible with the [`TitleBar`].
    pub fn title_bar_options() -> TitlebarOptions {
        TitlebarOptions {
            title: None,
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(16.0), px(17.0))),
        }
    }

    /// Windows/Linux: 单击立即进入窗口移动（配合 `window_control_area`），
    /// 双击最大化/还原。
    fn handle_title_click(&mut self, window: &mut Window) {
        let now = Instant::now();

        if let Some(prev_time) = self.last_click_time {
            let elapsed = now.duration_since(prev_time);
            if elapsed < DOUBLE_CLICK_THRESHOLD {
                // Double-click detected, toggle maximize
                window.zoom_window();
                self.last_click_time = None;
                return;
            }
        }

        // Single click - start window move
        self.last_click_time = Some(now);
        window.start_window_move();
    }

    /// macOS: 按下不立即拖拽，只有真正移动后才触发 `start_window_move`，
    /// 双击直接缩放窗口。避免与系统 traffic lights / TabBar 的点击冲突。
    fn handle_macos_press(&mut self, window: &mut Window) {
        let now = Instant::now();

        if let Some(prev_time) = self.last_click_time {
            let elapsed = now.duration_since(prev_time);
            if elapsed < DOUBLE_CLICK_THRESHOLD {
                // Double-click detected, toggle maximize
                self.should_move = false;
                window.zoom_window();
                self.last_click_time = None;
                return;
            }
        }

        self.last_click_time = Some(now);
        self.should_move = true;
    }
}

impl Default for TitleBar {
    fn default() -> Self {
        Self::new("title-bar")
    }
}

impl Render for TitleBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        let is_web = cfg!(target_family = "wasm");
        let is_linux = cfg!(target_os = "linux");
        let is_macos = cfg!(target_os = "macos");
        let theme = cx.theme().ui;
        let new_tab = self
            .tab_bar
            .as_ref()
            .and_then(|bar| bar.read(cx).new_tab_callback());
        // 胶囊菜单浮层：由标题栏渲染在下面那个 left 与胶囊左缘重合、
        // 宽度覆盖终端主区的 relative 容器里。
        let chip_menu = self
            .tab_bar
            .as_ref()
            .and_then(|bar| bar.read(cx).render_workspace_chip_menu());

        // TabBar 自行管理标签溢出滚动（overflow_x_scroll + ScrollHandle），
        // 外部无需感知可用宽度或溢出状态

        // Main title bar container - 与工作空间背景色一致
        div()
            .id(self.id.clone())
            .flex()
            .flex_row()
            .items_center()
            .h(TITLE_BAR_HEIGHT)
            .pt(px(4.0))
            // island：标题栏与窗口 frame 同色，不是卡片的一部分。
            .bg(cx.theme().island_frame_background())
            // 左侧内边距用固定占位块而不是 `.pl()`：后面的 relative 容器
            // 左缘正好落在终端 TabBar 起点（胶囊左缘），宽度一路延伸到
            // trailing / 新建按钮之前。胶囊菜单以它为 absolute 包含块，
            // 移动时由布局逐帧跟随，溢出时按终端主区宽度收缩而不是按窗口
            // 边界贴边跨进编辑器分栏。
            .child(div().w(self.left_padding).h_full().flex_none())
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    // TabBar (如果有) - 阻止事件冒泡以防止触发窗口拖拽
                    .when_some(self.tab_bar.clone(), |this, tab_bar| {
                        this.child(
                            div()
                                .flex_shrink(1.0)
                                .min_w_0() // 允许收缩到 0 宽度
                                .max_w_full()
                                // 阻止 TabBar 区域的鼠标事件冒泡到 TitleBar，防止触发窗口拖拽
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|_, _, _, cx| {
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(tab_bar),
                        )
                    })
                    .when_some(chip_menu, |this, menu| this.child(menu))
                    // 可拖拽区域容器 - 只有空白区域可以拖拽窗口
                    .child(
                        div()
                            .flex()
                            .h_full()
                            .flex_1()
                            // Windows/Linux: 使用 window_control_area
                            // macOS: 不使用 window_control_area，改用 GPUI 手动事件处理
                            .when(!is_macos && !is_web, |this| {
                                this.window_control_area(WindowControlArea::Drag)
                            })
                            // Right-click context menu on Linux
                            .when(is_linux && is_client_decorated && !is_web, |this| {
                                this.child(
                                    div()
                                        .top_0()
                                        .left_0()
                                        .absolute()
                                        .size_full()
                                        .h_full()
                                        .on_mouse_down(MouseButton::Right, move |ev, window, _| {
                                            window.show_window_menu(ev.position)
                                        }),
                                )
                            })
                            // macOS: 手动实现窗口拖拽（移动后才触发），双击缩放
                            .when(is_macos, |this| {
                                this.on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, _| {
                                        this.should_move = false;
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, _| {
                                        this.handle_macos_press(window);
                                    }),
                                )
                                .on_mouse_move(cx.listener(
                                    |this, event: &MouseMoveEvent, window, _| {
                                        // 按下的按钮已不在按压状态（例如按下后在
                                        // 标题栏外释放、或干脆没按下）时，清除可能
                                        // 卡住的拖拽标记，避免回到标题栏误触发拖拽。
                                        if event.pressed_button.is_none() {
                                            this.should_move = false;
                                            return;
                                        }
                                        if this.should_move {
                                            this.should_move = false;
                                            window.start_window_move();
                                        }
                                    },
                                ))
                            })
                            // Windows/Linux: 双击最大化/恢复，单击拖拽
                            .when(!is_macos && !is_web, |this| {
                                this.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, _| {
                                        this.handle_title_click(window);
                                    }),
                                )
                            }),
                    ),
            )
            // trailing 插槽：业务视图（如传输任务铃铛）
            .when_some(self.trailing.clone(), |this, trailing| this.child(trailing))
            // 固定右侧的新建标签按钮：在窗口控制按钮之前，macOS 下位于最右端
            .when_some(new_tab, |this, callback| {
                this.child(Self::render_new_tab_button(theme, callback))
            })
            // 窗口控制按钮组 (仅 Windows/Linux)
            .when(!is_macos && !is_web, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_row()
                        .h_full()
                        .flex_shrink_0()
                        // 最小化按钮
                        .child(
                            div()
                                .id("minimize-btn")
                                .flex()
                                .w(TITLE_BAR_HEIGHT)
                                .h_full()
                                .justify_center()
                                .items_center()
                                .hover(move |style| style.bg(theme.title_bar_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|_, _, window, _| {
                                    window.minimize_window();
                                }))
                                .child(
                                    gpui::svg()
                                        .size(px(16.))
                                        .text_color(theme.icon)
                                        .path(crate::assets::Icon::WindowMinimize.path()),
                                ),
                        )
                        // 最大化/恢复按钮
                        .child(
                            div()
                                .id("maximize-btn")
                                .flex()
                                .w(TITLE_BAR_HEIGHT)
                                .h_full()
                                .justify_center()
                                .items_center()
                                .hover(move |style| style.bg(theme.title_bar_hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|_, _, window, _| {
                                    window.zoom_window();
                                }))
                                .child(gpui::svg().size(px(16.)).text_color(theme.icon).path(
                                    if window.is_maximized() {
                                        crate::assets::Icon::WindowRestore.path()
                                    } else {
                                        crate::assets::Icon::WindowMaximize.path()
                                    },
                                )),
                        )
                        // 关闭按钮
                        .child(
                            div()
                                .id("close-btn")
                                .flex()
                                .w(TITLE_BAR_HEIGHT)
                                .h_full()
                                .justify_center()
                                .items_center()
                                .hover(move |style| style.bg(theme.error))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.quit();
                                }))
                                .child(
                                    gpui::svg()
                                        .size(px(16.))
                                        .text_color(theme.icon)
                                        .path(crate::assets::Icon::WindowClose.path()),
                                ),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::tab_bar::TabItem;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TitleBarHost {
        title_bar: Entity<TitleBar>,
    }

    impl Render for TitleBarHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.title_bar.clone())
        }
    }

    /// `+` 按钮固定在标题栏右侧：无论窗口变窄、标签增多，右缘始终贴住
    /// 标题栏右侧留白；点击仍触发新建标签回调。
    #[gpui::test]
    fn new_tab_button_stays_right_and_fires(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let clicked = Arc::new(AtomicUsize::new(0));
        let bar = cx.update(|cx| {
            TabBar::new_with_tabs("titlebar-new-tab-bar", cx, vec![TabItem::new("t1", "zsh")])
        });
        bar.update(cx, |bar, _| {
            let clicked = clicked.clone();
            bar.on_new_tab(move |_window, _cx| {
                clicked.fetch_add(1, Ordering::SeqCst);
            });
        });
        let title_bar = cx.update(|cx| {
            cx.new(|cx| TitleBar::new("titlebar-new-tab-test").with_tab_bar(bar.clone(), cx))
        });
        let window = cx.open_window(gpui::size(px(600.0), px(44.0)), {
            let title_bar = title_bar.clone();
            move |_, _| TitleBarHost {
                title_bar: title_bar.clone(),
            }
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();

        let margin = if cfg!(target_os = "macos") { 8.0 } else { 6.0 };
        let bounds = visual
            .debug_bounds("titlebar-new-tab")
            .expect("新建标签按钮应渲染在标题栏里");
        assert_eq!(bounds.size.width, px(32.0));
        assert_eq!(bounds.size.height, px(32.0));
        let right_gap = px(600.0) - bounds.right();
        assert!(
            (right_gap - px(margin)).abs() <= px(1.0),
            "按钮应贴近标题栏右缘：bounds={bounds:?}, gap={right_gap:?}"
        );

        let center = gpui::point(
            bounds.left() + bounds.size.width / 2.0,
            bounds.top() + bounds.size.height / 2.0,
        );
        visual.simulate_click(center, gpui::Modifiers::none());
        visual.run_until_parked();
        assert_eq!(
            clicked.load(Ordering::SeqCst),
            1,
            "点击标题栏 + 按钮必须触发新建标签回调"
        );

        // 标签变多、窗口变窄后，按钮仍在标题栏右侧而不是跟着标签走。
        for index in 0..5 {
            let tab = TabItem::new(format!("extra-{index}"), "long-tab-title");
            bar.update(cx, |bar, cx| bar.add_tab(tab, cx));
        }
        visual.simulate_resize(gpui::size(px(280.0), px(44.0)));
        visual.run_until_parked();
        let bounds = visual
            .debug_bounds("titlebar-new-tab")
            .expect("窄窗口下按钮仍应渲染");
        let right_gap = px(280.0) - bounds.right();
        assert!(
            (right_gap - px(margin)).abs() <= px(1.0),
            "窄窗口下按钮仍须固定在右缘：bounds={bounds:?}, gap={right_gap:?}"
        );
    }
}
