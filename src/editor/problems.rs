//! 诊断/问题标签页（Problems）。
//!
//! 把**当前打开标签**的诊断聚合到一处：文件名分组、严重级别排序、可点击
//! 跳回对应文件与范围。数据由 `Editor::collect_problems_snapshot` 生成，
//! 本模块只负责展示与转发点击；这样聚合逻辑可以复用编辑器已经持有的
//! `DiagnosticSet`（语法诊断 + LSP publishDiagnostics），不必再维护第二份
//! 诊断缓存。

use std::ops::Range;
use std::path::Path;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Hsla, Render, ScrollHandle, SharedString, Styled, WeakEntity, Window, div,
    px, svg,
};

use crate::assets::file_icon_or_default;
use crate::editor::editor::Editor;
use crate::editor::syntax::DiagnosticSeverity;
use crate::theme::ActiveTheme as _;

/// 问题标签页在编辑器标签栏里的固定 id。
pub const PROBLEMS_TAB_ID: &str = "problems";

/// 一条可跳转的问题。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemEntry {
    /// 所属文件标签 id。
    pub tab_id: SharedString,
    /// 诊断在文件中的字节范围（点击时选中它）。
    pub range: Range<usize>,
    /// 0 基行号。
    pub line: usize,
    /// 0 基列号（字符列）。
    pub column: usize,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
}

impl ProblemEntry {
    /// 行列显示（编辑器习惯 1 基）。
    pub fn position_label(&self) -> String {
        format!("{}:{}", self.line + 1, self.column + 1)
    }
}

/// 同一文件下的问题组。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemGroup {
    pub tab_id: SharedString,
    pub label: String,
    pub path: String,
    pub entries: Vec<ProblemEntry>,
}

/// 一次聚合结果。可按值比较，用于避免无变化时重绘。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProblemsSnapshot {
    pub groups: Vec<ProblemGroup>,
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
    pub hints: usize,
}

impl ProblemsSnapshot {
    pub fn total(&self) -> usize {
        self.groups.iter().map(|g| g.entries.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|g| g.entries.is_empty())
    }
}

/// 问题标签页视图。
pub struct ProblemsView {
    host: WeakEntity<Editor>,
    snapshot: ProblemsSnapshot,
    scroll: ScrollHandle,
}

impl ProblemsView {
    pub fn new(
        host: WeakEntity<Editor>,
        snapshot: ProblemsSnapshot,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            host,
            snapshot,
            scroll: ScrollHandle::new(),
        }
    }

    /// 用最新聚合结果刷新视图；内容没变时连 notify 都省掉。
    pub fn set_snapshot(&mut self, snapshot: ProblemsSnapshot, cx: &mut Context<Self>) {
        if self.snapshot != snapshot {
            self.snapshot = snapshot;
            cx.notify();
        }
    }

    pub fn snapshot(&self) -> &ProblemsSnapshot {
        &self.snapshot
    }
}

impl Render for ProblemsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let background = cx.theme().editor_background();
        let total = self.snapshot.total();

        let mut header_left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .text_sm()
            .text_color(theme.text_muted)
            .child(format!("问题 · {total}"));
        if total > 0 {
            let mut counts = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .text_xs()
                .text_color(theme.text_muted);
            for (count, label, color) in [
                (self.snapshot.errors, "错误", theme.error),
                (self.snapshot.warnings, "警告", theme.warning),
                (self.snapshot.infos, "信息", theme.accent),
                (self.snapshot.hints, "提示", theme.text_subtle),
            ] {
                if count > 0 {
                    counts = counts.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(div().size(px(6.0)).rounded_full().bg(color))
                            .child(format!("{label} {count}")),
                    );
                }
            }
            header_left = header_left.child(counts);
        }

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(30.0))
            .px(px(10.0))
            .flex_shrink_0()
            .border_b(px(0.5))
            .border_color(theme.menu_border)
            .child(header_left);

        let body = if self.snapshot.is_empty() {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_muted)
                .child("当前没有诊断")
                .into_any_element()
        } else {
            let host = self.host.clone();
            let groups = self.snapshot.groups.clone();
            div()
                .id("problems-scroll")
                .flex()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .flex_col()
                .py(px(4.0))
                .children(
                    groups
                        .into_iter()
                        .enumerate()
                        .map(move |(group_index, group)| {
                            render_group(group_index, group, host.clone(), cx)
                        })
                        .collect::<Vec<_>>(),
                )
                .into_any_element()
        };

        div()
            .id("problems-view")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(background)
            .text_color(theme.text)
            .child(header)
            .child(body)
    }
}

fn severity_color(severity: DiagnosticSeverity, theme: &crate::theme::UiTheme) -> Hsla {
    match severity {
        DiagnosticSeverity::Error => theme.error,
        DiagnosticSeverity::Warning => theme.warning,
        DiagnosticSeverity::Info => theme.accent,
        DiagnosticSeverity::Hint => theme.text_subtle,
    }
}

fn render_group(
    group_index: usize,
    group: ProblemGroup,
    host: WeakEntity<Editor>,
    cx: &mut Context<ProblemsView>,
) -> AnyElement {
    let theme = cx.theme().ui;
    let file_path = Path::new(&group.path);
    let icon = file_icon_or_default(file_path);

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(10.0))
        .pt(px(8.0))
        .pb(px(3.0))
        .child(
            svg()
                .path(icon.path())
                .size(px(14.0))
                .text_color(theme.text_muted),
        )
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(group.label.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .text_color(theme.text_muted)
                .child(group.path.clone()),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.text_muted)
                .child(format!("{}", group.entries.len())),
        );

    let rows = group
        .entries
        .into_iter()
        .enumerate()
        .map(move |(entry_index, entry)| {
            render_entry(group_index, entry_index, entry, host.clone(), cx)
        })
        .collect::<Vec<_>>();

    div()
        .flex()
        .flex_col()
        .child(header)
        .children(rows)
        .into_any_element()
}

fn render_entry(
    group_index: usize,
    entry_index: usize,
    entry: ProblemEntry,
    host: WeakEntity<Editor>,
    cx: &mut Context<ProblemsView>,
) -> AnyElement {
    let theme = cx.theme().ui;
    let color = severity_color(entry.severity, &theme);
    let position = entry.position_label();
    let message = entry.message.clone();
    let source = entry.source.clone();

    div()
        .id(format!("problem-row-{group_index}-{entry_index}"))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .h(px(24.0))
        .mx(px(4.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(|this| this.bg(theme.tab_hover_background))
        .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_sm()
                .child(message),
        )
        .when_some(source, |this, source| {
            this.child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.text_muted)
                    .child(source),
            )
        })
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.text_muted)
                .child(position),
        )
        .on_click(move |_, window, cx| {
            let tab_id = entry.tab_id.clone();
            let range = entry.range.clone();
            host.update(cx, |editor, cx| {
                editor.open_problem_entry(&tab_id, &range, window, cx);
            })
            .ok();
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_total_and_empty_follow_groups() {
        let empty = ProblemsSnapshot::default();
        assert!(empty.is_empty());
        assert_eq!(empty.total(), 0);

        let entry = ProblemEntry {
            tab_id: "editor-a.rs".into(),
            range: 0..1,
            line: 0,
            column: 0,
            severity: DiagnosticSeverity::Error,
            message: "bad".into(),
            source: None,
        };
        let snapshot = ProblemsSnapshot {
            groups: vec![ProblemGroup {
                tab_id: "editor-a.rs".into(),
                label: "a.rs".into(),
                path: "a.rs".into(),
                entries: vec![entry],
            }],
            errors: 1,
            ..Default::default()
        };
        assert!(!snapshot.is_empty());
        assert_eq!(snapshot.total(), 1);
    }
}
