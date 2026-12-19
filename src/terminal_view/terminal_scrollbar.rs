//! Terminal scrollbar - based on Zed's implementation approach

use gpui::{
    App, Bounds, Corners, Edges, Entity, Hsla, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Window, px, quad, size,
};

use crate::terminal::terminal::Terminal;

/// Minimum thumb size — bumped up for better visibility.
pub(crate) const MINIMUM_THUMB_SIZE: Pixels = px(24.);

/// Scrollbar thumb corner radius
const THUMB_CORNER_RADIUS: Pixels = px(4.);

/// Compute scrollbar thumb Y offset and size from terminal metrics.
/// Returns `None` when no scrollbar is needed (content fits in viewport).
///
/// `thumb_size` is the visible fraction of the **track height** (not of the
/// grid's floored pixel height): the track usually equals the viewport height,
/// but may include up to one line of remainder. `display_offset = 0` means
/// the newest content (bottom), `max_scroll_lines` means the oldest (top).
pub(crate) fn calculate_thumb_metrics(
    total_lines: usize,
    viewport_lines: usize,
    display_offset: usize,
    line_height: Pixels,
    viewport_height: Pixels,
) -> Option<(Pixels, Pixels)> {
    if total_lines == 0 || viewport_lines == 0 || total_lines <= viewport_lines {
        return None;
    }
    if line_height <= px(0.0) || viewport_height <= px(0.0) {
        return None;
    }

    let max_scroll_lines = total_lines - viewport_lines;
    let visible_fraction = (viewport_lines as f32 / total_lines as f32).clamp(0.0, 1.0);
    let thumb_size = MINIMUM_THUMB_SIZE.max(px(viewport_height.as_f32() * visible_fraction));
    if thumb_size >= viewport_height {
        return None;
    }

    let clamped_offset = display_offset.min(max_scroll_lines);
    let scroll_offset = max_scroll_lines - clamped_offset;
    let track_range = (viewport_height - thumb_size).as_f32();
    let thumb_y = px((scroll_offset as f32 / max_scroll_lines as f32) * track_range);

    Some((thumb_y, thumb_size))
}

/// Zed-style scrollbar thumb color
/// Uses a semi-transparent gray similar to Zed's neutral().light_alpha().step_4()
fn scrollbar_thumb_color() -> Hsla {
    Hsla {
        h: 0.0,
        s: 0.0,
        l: 0.55,
        a: 0.35,
    }
}

/// Terminal scrollbar component
pub struct TerminalScrollbar {
    terminal: Entity<Terminal>,
}

impl TerminalScrollbar {
    pub fn new(terminal: Entity<Terminal>, _cx: &mut App) -> Self {
        Self { terminal }
    }
}

impl IntoElement for TerminalScrollbar {
    type Element = ScrollbarElement;

    fn into_element(self) -> Self::Element {
        ScrollbarElement {
            terminal: self.terminal,
        }
    }
}

/// Scrollbar element
pub struct ScrollbarElement {
    terminal: Entity<Terminal>,
}

impl gpui::Element for ScrollbarElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        Some(gpui::ElementId::Name("terminal-scrollbar".into()))
    }

    crate::impl_source_location_none!();

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _iid: Option<&gpui::InspectorElementId>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let mut style = gpui::Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = gpui::relative(1.0).into();
        (_window.request_layout(style, [], _cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _iid: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _iid: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let track_bounds = bounds;
        let viewport_size = track_bounds.size.height;

        if viewport_size <= px(0.0) {
            return;
        }

        // Get terminal metrics from the live grid, not `last_content` snapshot:
        // the snapshot lags until the next render/prepaint, which makes the thumb
        // trail behind wheel/drag updates by a frame or more.
        let term = self.terminal.read(cx);
        let line_height = term.terminal_bounds.line_height;
        let (total_lines, viewport_lines, display_offset, _) = term.scrollbar_metrics();

        // Only show scrollbar when there's scrollable content
        // (when total_lines > viewport_lines)
        if total_lines == 0 || viewport_lines == 0 || total_lines <= viewport_lines {
            return; // No scrollbar needed
        }

        let Some((start_offset, thumb_size)) = calculate_thumb_metrics(
            total_lines,
            viewport_lines,
            display_offset,
            line_height,
            viewport_size,
        ) else {
            return; // No scrollbar needed
        };

        // Thumb fills the track width (no padding) for a cleaner look
        let thumb_y = track_bounds.origin.y + start_offset;
        let thumb_width = track_bounds.size.width;
        let thumb_height = thumb_size;

        let thumb_bounds = Bounds::new(
            Point::new(track_bounds.origin.x, thumb_y),
            size(thumb_width, thumb_height),
        );

        // Paint thumb with Zed-style color and rounded corners
        let thumb_color = scrollbar_thumb_color();
        window.paint_quad(quad(
            thumb_bounds,
            Corners::all(THUMB_CORNER_RADIUS),
            thumb_color,
            Edges::default(),
            Hsla::transparent_black(),
            gpui::BorderStyle::default(),
        ));

        // Get the persistent drag offset from Terminal
        let thumb_offset = self.terminal.read(cx).scrollbar_drag_offset.clone();

        // Clone for event handlers
        let terminal = self.terminal.clone();
        let terminal_for_down = terminal.clone();
        let thumb_bounds_for_down = thumb_bounds;
        let track_bounds_for_move = track_bounds;

        // Mouse down handler - start dragging (thumb) or page-scroll (track).
        //
        // These are window-level listeners: they are invoked once per dispatch
        // phase (capture and bubble). Guard on `phase.bubble()` so each event
        // is handled exactly once, and use `stop_propagation()` for any click
        // inside the track so the underlying terminal element does not start
        // a text selection (the scrollbar paints after the terminal element,
        // so in the bubble phase this handler runs first).
        window.on_mouse_event({
            let thumb_offset = thumb_offset.clone();
            let track_bounds_for_down = track_bounds;
            move |event: &MouseDownEvent, phase, _window, cx| {
                if !phase.bubble() || event.button != MouseButton::Left {
                    return;
                }

                if !track_bounds_for_down.contains(&event.position) {
                    return;
                }

                if thumb_bounds_for_down.contains(&event.position) {
                    // Thumb: start dragging at the clicked offset.
                    let offset = event.position.y - thumb_bounds_for_down.origin.y;
                    thumb_offset.set(Some(offset));
                } else if event.position.y < thumb_bounds_for_down.origin.y {
                    // Track above the thumb: page up (towards older scrollback).
                    terminal_for_down.update(cx, |t, cx| {
                        let (_, viewport_lines, current, max_scroll_lines) =
                            t.scrollbar_metrics();
                        let target = current.saturating_add(viewport_lines).min(max_scroll_lines);
                        t.set_display_offset(target, cx);
                    });
                } else {
                    // Track below the thumb: page down (towards newest content).
                    terminal_for_down.update(cx, |t, cx| {
                        let (_, viewport_lines, current, _) = t.scrollbar_metrics();
                        let target = current.saturating_sub(viewport_lines);
                        t.set_display_offset(target, cx);
                    });
                }
                cx.stop_propagation();
            }
        });

        // Mouse move handler - dragging in progress
        window.on_mouse_event({
            let thumb_offset = thumb_offset.clone();
            move |event: &MouseMoveEvent, phase, _window, cx| {
                if !phase.bubble() {
                    return;
                }

                // Check if we're dragging the scrollbar
                let Some(offset) = thumb_offset.get() else {
                    return;
                };

                if !event.dragging() {
                    // The matching mouse-up was missed (e.g. released outside the
                    // window): drop the stale drag state instead of locking future
                    // moves to the scrollbar.
                    thumb_offset.set(None);
                    return;
                }

                let viewport_size = track_bounds_for_move.size.height;
                let mouse_y = event.position.y - track_bounds_for_move.origin.y;

                terminal.update(cx, |t, cx| {
                    let line_height = t.terminal_bounds.line_height;
                    let (total_lines, viewport_lines, _, max_scroll_lines) =
                        t.scrollbar_metrics();
                    let Some((_, thumb_size)) = calculate_thumb_metrics(
                        total_lines,
                        viewport_lines,
                        0,
                        line_height,
                        viewport_size,
                    ) else {
                        return;
                    };
                    if viewport_size <= thumb_size {
                        return;
                    }

                    // Keep the pointer's initial grab offset inside the thumb so
                    // the thumb tracks the cursor 1:1 instead of snapping its top.
                    let thumb_start = (mouse_y - offset)
                        .clamp(px(0.0), viewport_size - thumb_size);
                    let percentage =
                        thumb_start.as_f32() / (viewport_size - thumb_size).as_f32();

                    // percentage 0.0 = top (oldest) -> display_offset = max_scroll_lines
                    // percentage 1.0 = bottom (newest) -> display_offset = 0
                    let new_display_offset =
                        ((1.0 - percentage) * max_scroll_lines as f32).round() as usize;
                    t.set_display_offset(new_display_offset.min(max_scroll_lines), cx);
                });
                cx.stop_propagation();
            }
        });

        // Mouse up handler - end dragging
        window.on_mouse_event({
            // `move` 闭包会直接按值捕获 `thumb_offset`（此处是它的最后一处使用）。
            move |_event: &MouseUpEvent, phase, _window, _cx| {
                if !phase.bubble() {
                    return;
                }
                thumb_offset.set(None);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_metrics_map_scroll_range_to_track_accurately() {
        // 100 行内容、20 行视口、200px 轨道：thumb = 20/100 * 200 = 40px。
        let (bottom_y, thumb) = calculate_thumb_metrics(100, 20, 0, px(10.0), px(200.0)).unwrap();
        assert_eq!(thumb, px(40.0));
        assert_eq!(bottom_y, px(160.0));

        // 滚到一半：y = 80。
        let (mid_y, _) = calculate_thumb_metrics(100, 20, 40, px(10.0), px(200.0)).unwrap();
        assert_eq!(mid_y, px(80.0));

        // 滚到最顶：y = 0。
        let (top_y, _) = calculate_thumb_metrics(100, 20, 80, px(10.0), px(200.0)).unwrap();
        assert_eq!(top_y, px(0.0));

        // 越界 offset 也clamp 在顶/底，不产生负值或越界 thumb。
        let (clamped_top, _) = calculate_thumb_metrics(100, 20, 999, px(10.0), px(200.0)).unwrap();
        assert_eq!(clamped_top, px(0.0));
    }

    #[test]
    fn thumb_size_uses_track_height_not_floored_viewport_px() {
        // 轨道高 380px，视口 24/100 可见：thumb = 380 * 0.24 = 91.2px。
        let (_, thumb) = calculate_thumb_metrics(100, 24, 0, px(15.0), px(380.0)).unwrap();
        assert!((thumb.as_f32() - 91.2).abs() < 0.01, "thumb = {thumb:?}");
    }

    #[test]
    fn thumb_hidden_when_content_fits_or_track_too_small() {
        assert!(calculate_thumb_metrics(20, 20, 0, px(10.0), px(200.0)).is_none());
        assert!(calculate_thumb_metrics(100, 20, 0, px(10.0), px(20.0)).is_none());
        assert!(calculate_thumb_metrics(100, 20, 0, px(0.0), px(200.0)).is_none());
    }
}
