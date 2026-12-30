//! 统一光标闪烁状态机，编辑器输入框与终端视图共用。
//!
//! 对标 Zed `BlinkManager` 与 Alacritty 打字暂停语义，支持平滑渐变：
//! 每个相位末尾的 [`FADE`] 窗口内不透明度线性淡出 / 淡入，其余时间保持
//! 0.0 或 1.0，窗口内由视图侧依据 [`BlinkCursor::needs_repaint`] 续订重绘帧，
//! 静止相位不空转渲染循环。

use gpui::{Context, Pixels, Task, px};
use std::time::{Duration, Instant};

pub(crate) const BLINK_INTERVAL: Duration = Duration::from_millis(500);
const INPUT_PAUSE_DELAY: Duration = Duration::from_millis(500);
const TERMINAL_PAUSE_DELAY: Duration = Duration::from_millis(300);
/// 相位末尾的淡出 / 淡入时长。
const FADE: Duration = Duration::from_millis(100);
/// 淡出窗口开始的时刻（相位起点之后这么久）。
const FADE_LEAD: Duration = BLINK_INTERVAL.saturating_sub(FADE);

// On Windows, Linux, we should use integer to avoid blurry cursor.
#[cfg(not(target_os = "macos"))]
pub(crate) const CURSOR_WIDTH: Pixels = px(2.);
#[cfg(target_os = "macos")]
pub(crate) const CURSOR_WIDTH: Pixels = px(1.5);

pub struct BlinkCursor {
    visible: bool,
    paused: bool,
    enabled: bool,
    blink_enabled: bool,
    pause_delay: Duration,
    /// `true`（输入框模式）：`disable`/`stop` 时隐藏光标；
    /// `false`（终端模式）：`stop` 时保持实心可见（未启用闪烁即常显）。
    hide_on_disable: bool,
    /// 当前相位（显示 / 隐藏）的起始时刻，用于计算淡入淡出进度。
    phase_start: Instant,
    epoch: usize,
    _task: Task<()>,
}

impl Default for BlinkCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl BlinkCursor {
    /// 输入框/编辑器模式：打字暂停 500ms，失焦停止后隐藏光标。
    pub fn new() -> Self {
        Self {
            visible: true,
            paused: false,
            enabled: false,
            blink_enabled: true,
            pause_delay: INPUT_PAUSE_DELAY,
            hide_on_disable: true,
            phase_start: Instant::now(),
            epoch: 0,
            _task: Task::ready(()),
        }
    }

    /// 终端模式：打字暂停 300ms，停止闪烁后保持实心可见。
    pub fn for_terminal() -> Self {
        Self {
            visible: true,
            paused: false,
            enabled: false,
            blink_enabled: true,
            pause_delay: TERMINAL_PAUSE_DELAY,
            hide_on_disable: false,
            phase_start: Instant::now(),
            epoch: 0,
            _task: Task::ready(()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.enable(cx);
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.disable(cx);
    }

    pub fn enable(&mut self, cx: &mut Context<Self>) {
        if self.enabled {
            return;
        }
        self.enabled = true;
        self.paused = false;
        self.visible = true;
        self.phase_start = Instant::now();
        if self.blink_enabled {
            self.blink_loop(cx);
        }
        cx.notify();
    }

    pub fn disable(&mut self, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.enabled = false;
        self.paused = false;
        self.visible = !self.hide_on_disable;
        self.phase_start = Instant::now();
        self._task = Task::ready(());
        cx.notify();
    }

    pub fn show_cursor(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            self.visible = true;
            self.phase_start = Instant::now();
            cx.notify();
        }
    }

    pub fn set_blink_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.blink_enabled = enabled;
        if !enabled {
            self.epoch = self.epoch.wrapping_add(1);
            self._task = Task::ready(());
            self.show_cursor(cx);
        } else if self.enabled {
            self.visible = true;
            self.phase_start = Instant::now();
            self.blink_loop(cx);
            cx.notify();
        }
    }

    /// 光标当前的绘制不透明度（0.0 = 完全隐藏，1.0 = 实心）。
    pub fn opacity(&self) -> f32 {
        if !self.blink_enabled || self.paused {
            return 1.0;
        }
        if !self.enabled {
            return if self.hide_on_disable {
                if self.visible { 1.0 } else { 0.0 }
            } else {
                1.0
            };
        }
        let fade = self.fade_progress();
        if self.visible { fade } else { 1.0 - fade }
    }

    /// 光标是否应当绘制。
    pub fn visible(&self) -> bool {
        if !self.blink_enabled || self.paused {
            return true;
        }
        if !self.hide_on_disable {
            return self.opacity() > 0.0;
        }
        self.visible
    }

    /// 是否正处于淡入 / 淡出窗口内，需要连续重绘。
    pub fn needs_repaint(&self) -> bool {
        self.enabled
            && self.blink_enabled
            && !self.paused
            && self.phase_start.elapsed() >= FADE_LEAD
    }

    /// 相位内剩余时间对应的淡入淡出进度：1.0 = 尚未进入窗口，0.0 = 窗口结束。
    fn fade_progress(&self) -> f32 {
        let remaining = BLINK_INTERVAL.saturating_sub(self.phase_start.elapsed());
        (remaining.as_secs_f32() / FADE.as_secs_f32()).min(1.0)
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) {
        self.pause_blinking(cx);
    }

    /// 打字/移动期间暂停闪烁并保持常显，超时后恢复相位循环。
    pub fn pause_blinking(&mut self, cx: &mut Context<Self>) {
        if !self.hide_on_disable && !self.enabled {
            return;
        }
        self.paused = true;
        self.visible = true;
        self.phase_start = Instant::now();
        cx.notify();

        let epoch = self.next_epoch();
        let delay = self.pause_delay;
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            if let Some(this) = this.upgrade() {
                #[allow(clippy::let_unit_value)]
                let _ = this.update(cx, |this, cx| {
                    if this.epoch != epoch || !this.enabled {
                        return;
                    }
                    this.paused = false;
                    // 打字停止后先完整显示一个相位再淡出，避免从「暂停实心」
                    // 直接硬切到隐藏相位。
                    this.visible = true;
                    this.phase_start = Instant::now();
                    if this.blink_enabled {
                        this.blink_loop(cx);
                    }
                });
            }
        });
    }

    /// 启动相位循环：每个相位在 [`FADE_LEAD`] 处唤醒一次（进入淡出 / 淡入
    /// 窗口），再在 [`FADE`] 之后翻转相位。
    fn blink_loop(&mut self, cx: &mut Context<Self>) {
        let epoch = self.next_epoch();
        self._task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(FADE_LEAD).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.epoch != epoch || !this.enabled || !this.blink_enabled || this.paused {
                            return false;
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }

                cx.background_executor().timer(FADE).await;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.epoch != epoch || !this.enabled || !this.blink_enabled || this.paused {
                            return false;
                        }
                        this.visible = !this.visible;
                        this.phase_start = Instant::now();
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        });
    }

    fn next_epoch(&mut self) -> usize {
        self.epoch = self.epoch.wrapping_add(1);
        self.epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_terminal_cursor() -> BlinkCursor {
        BlinkCursor::for_terminal()
    }

    #[test]
    fn disabled_terminal_cursor_is_always_visible() {
        let blink = new_terminal_cursor();
        assert!(!blink.enabled());
        assert!(blink.visible());
        assert_eq!(blink.opacity(), 1.0);
        assert!(!blink.needs_repaint());
    }

    #[test]
    fn visible_when_paused_even_if_internal_visible_is_false() {
        let mut blink = new_terminal_cursor();
        blink.enabled = true;
        blink.visible = false;
        blink.paused = true;
        assert!(blink.visible());
        assert_eq!(blink.opacity(), 1.0);
        assert!(!blink.needs_repaint());
    }

    #[test]
    fn hidden_phase_only_returns_false_when_enabled_and_not_paused() {
        let mut blink = new_terminal_cursor();
        blink.enabled = true;
        blink.paused = false;
        blink.visible = false;
        assert!(!blink.visible());
        assert_eq!(blink.opacity(), 0.0);
        assert!(!blink.needs_repaint());
    }

    #[test]
    fn fade_out_at_end_of_visible_phase() {
        let mut blink = new_terminal_cursor();
        blink.enabled = true;
        blink.visible = true;
        blink.phase_start = Instant::now() - Duration::from_millis(450);
        let opacity = blink.opacity();
        assert!((opacity - 0.5).abs() < 0.1, "淡出中点应约 0.5: {opacity}");
        assert!(blink.needs_repaint());
    }

    #[test]
    fn fade_in_at_end_of_hidden_phase() {
        let mut blink = new_terminal_cursor();
        blink.enabled = true;
        blink.visible = false;
        blink.phase_start = Instant::now() - Duration::from_millis(450);
        let opacity = blink.opacity();
        assert!((opacity - 0.5).abs() < 0.1, "淡入中点应约 0.5: {opacity}");
        assert!(blink.needs_repaint());
    }

    #[test]
    fn steady_phases_do_not_request_repaint() {
        let mut blink = new_terminal_cursor();
        blink.enabled = true;
        blink.visible = true;
        blink.phase_start = Instant::now() - Duration::from_millis(100);
        assert_eq!(blink.opacity(), 1.0);
        assert!(!blink.needs_repaint());

        blink.visible = false;
        blink.phase_start = Instant::now() - Duration::from_millis(100);
        assert_eq!(blink.opacity(), 0.0);
        assert!(!blink.needs_repaint());
    }

    #[test]
    fn input_cursor_solid_mode_stays_opaque() {
        let mut blink = BlinkCursor::new();
        blink.enabled = true;
        blink.visible = false;
        blink.blink_enabled = false;
        assert!(blink.visible());
        assert_eq!(blink.opacity(), 1.0);
        assert!(!blink.needs_repaint());
    }
}
