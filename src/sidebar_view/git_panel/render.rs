use super::*;

impl GitPanel {
    fn render_top_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let change_count = self.unique_change_count();
        let stash_count = self.stashes.len();
        let worktree_count = self.worktrees.len();
        let tree_mode = self.tree_mode;
        let is_multi_repo = self.repos.len() > 1;
        let active_repo_label = self.active_repo_label();
        let active_tab = self.active_tab;
        let syncing = self.syncing;
        let in_progress_op = self.in_progress_op;
        let branch_label = self
            .branch_name
            .clone()
            .unwrap_or_else(|| "无提交".to_string());
        let branch_tooltip = match self.branch_status.as_ref() {
            Some((ahead, behind, Some(upstream))) => {
                format!("点击切换分支 · {branch_label} → {upstream}（↑{ahead} ↓{behind}）")
            }
            _ => format!("点击切换分支 · 当前：{branch_label}"),
        };

        let toolbar_btn = |id: &'static str, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(22.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.08)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(13.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let toolbar_row = div()
            .w_full()
            .h(px(30.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child("源代码管理"),
            )
            .when(change_count > 0, |this| {
                this.child(
                    div()
                        .flex_none()
                        .px(px(6.0))
                        .h(px(16.0))
                        .rounded(px(8.0))
                        .bg(theme.text.opacity(0.08))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child(change_count.to_string()),
                )
            })
            .child(div().flex_1())
            .when(active_tab == GitPanelTab::Changes, |this| {
                this.child(
                    toolbar_btn(
                        "git-toggle-view-mode",
                        if tree_mode {
                            Icon::Stack
                        } else {
                            Icon::FolderOutline
                        },
                        if tree_mode {
                            "切换为列表视图"
                        } else {
                            "切换为树形视图"
                        },
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_view_mode(cx);
                        }),
                    ),
                )
                .when(!self.file_entries.is_empty(), |this| {
                    this.child(
                        toolbar_btn("git-collapse-all", Icon::CollapseFolders, "折叠/展开全部")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_collapse_all(cx);
                                }),
                            ),
                    )
                })
                .when(self.repo.is_some(), |this| {
                    this.child(
                        toolbar_btn("git-review-all", Icon::Eye, "审核全部未提交更改")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(repo) = this.repo.clone() {
                                        cx.emit(GitPanelEvent::OpenAllChanges { repo });
                                    }
                                }),
                            ),
                    )
                })
            })
            .child(
                toolbar_btn("git-refresh", Icon::RefreshThick, "刷新").on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.op_error = None;
                        this.refresh(cx);
                    }),
                ),
            )
            .child(
                toolbar_btn("git-more-menu", Icon::Ellipsis, "更多操作").on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_more_menu(event.position, window, cx);
                    }),
                ),
            );

        let (ahead, behind, upstream) = self
            .branch_status
            .clone()
            .unwrap_or((0, 0, None));
        let show_publish = !syncing && upstream.is_none() && self.branch_name.is_some();

        let _ = (&active_repo_label, &branch_label, &branch_tooltip);
        let repo_select = self.repo_select.clone();
        let branch_select = self.branch_select.clone();
        let context_row = div()
            .id("git-context-row")
            .w_full()
            .px(px(8.0))
            .pb(px(6.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .when(is_multi_repo, |this| {
                this.when_some(repo_select, |this, select| {
                    this.child(
                        div()
                            .id("git-repo-picker")
                            .flex_none()
                            .max_w(px(110.0))
                            .min_w_0()
                            .child(select),
                    )
                })
            })
            .child(
                div()
                    .id("git-branch-pill")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .when_some(branch_select, |this, select| this.child(select)),
            )
            .when(syncing, |this| {
                this.child(
                    div()
                        .flex_none()
                        .h(px(24.0))
                        .px(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("同步中…"),
                )
            })
            .when(!syncing && behind > 0, |this| {
                let up_tip = upstream
                    .as_deref()
                    .map(|u| format!("从 {u} 拉取 {behind} 个提交（git pull）"))
                    .unwrap_or_else(|| format!("拉取 {behind} 个提交（git pull）"));
                this.child(
                    div()
                        .id("git-sync-pull")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.text.opacity(0.06))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.11)).text_color(theme.text))
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .tooltip(Tooltip::text(up_tip))
                        .child(format!("↓{behind}"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.pull(cx);
                            }),
                        ),
                )
            })
            .when(!syncing && ahead > 0, |this| {
                let up_tip = upstream
                    .as_deref()
                    .map(|u| format!("推送 {ahead} 个提交到 {u}（git push）"))
                    .unwrap_or_else(|| format!("推送 {ahead} 个提交（git push）"));
                this.child(
                    div()
                        .id("git-sync-push")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.accent.opacity(0.14))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent.opacity(0.22)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.accent)
                        .tooltip(Tooltip::text(up_tip))
                        .child(format!("↑{ahead}"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.push(cx);
                            }),
                        ),
                )
            })
            .when(show_publish, |this| {
                this.child(
                    div()
                        .id("git-sync-publish")
                        .flex_none()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.accent.opacity(0.14))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent.opacity(0.22)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .tooltip(Tooltip::text("发布当前分支到远端（git push -u origin HEAD）"))
                        .child("发布")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.push(cx);
                            }),
                        ),
                )
            });

        let in_progress_banner = in_progress_op.map(|op| {
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(theme.warning_background)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.warning)
                        .child(format!("正在进行{}", op.label())),
                )
                .child(
                    div()
                        .id("git-abort-in-progress")
                        .flex_none()
                        .h(px(20.0))
                        .px(px(8.0))
                        .rounded(px(5.0))
                        .bg(theme.warning.opacity(0.18))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.warning.opacity(0.28)))
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.warning)
                        .child("中止")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.abort_in_progress_op(op, window, cx);
                            }),
                        ),
                )
        });

        let new_branch_epoch = self.new_branch_epoch;
        let new_branch_bar = self.creating_branch.then(|| {
            let editor = self.new_branch_editor.clone();
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(6.0))
                .rounded(px(8.0))
                .bg(theme.elevated_background.opacity(0.75))
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.panel_background.opacity(0.85))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .when_some(editor, |this, ed| this.child(EditorInput::new(&ed))),
                )
                .child(
                    div()
                        .id("git-new-branch-confirm")
                        .flex_none()
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme.accent)
                        .text_color(theme.accent_foreground)
                        .flex()
                        .items_center()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .cursor_pointer()
                        .child("创建")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_new_branch(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("git-new-branch-cancel")
                        .flex_none()
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_new_branch(cx);
                            }),
                        ),
                )
                .with_animation(
                    ("git-new-branch-bar", new_branch_epoch),
                    gpui::Animation::new(Duration::from_millis(150)).with_easing(gpui::ease_in_out),
                    |this, delta| {
                        this.opacity(0.2 + 0.8 * delta)
                            .mt(px(-6.0 * (1.0 - delta)))
                    },
                )
        });

        let tab_btn = |tab: GitPanelTab, label: String, count: Option<usize>| {
            let active = active_tab == tab;
            div()
                .id(format!("git-subtab-{tab:?}"))
                .flex_1()
                .min_w_0()
                .h(px(22.0))
                .px(px(4.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(3.0))
                .cursor_pointer()
                .text_xs()
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if active { theme.text } else { theme.text_muted })
                .when(active, |this| this.bg(theme.elevated_background))
                .when(!active, |this| {
                    this.hover(|s| s.text_color(theme.text))
                })
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .child(label),
                )
                .when_some(count.filter(|&c| c > 0), |this, c| {
                    this.child(
                        div()
                            .flex_none()
                            .text_color(if active {
                                theme.accent
                            } else {
                                theme.text_subtle
                            })
                            .child(c.to_string()),
                    )
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.switch_tab(tab, cx);
                    }),
                )
        };

        let tab_strip = div()
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(2.0))
            .rounded(px(7.0))
            .bg(theme.text.opacity(0.06))
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(tab_btn(
                GitPanelTab::Changes,
                "更改".to_string(),
                Some(change_count),
            ))
            .child(tab_btn(GitPanelTab::History, "历史".to_string(), None))
            .child(tab_btn(
                GitPanelTab::Stash,
                "贮藏".to_string(),
                Some(stash_count),
            ))
            .child(tab_btn(
                GitPanelTab::Worktrees,
                "工作树".to_string(),
                (worktree_count > 1).then_some(worktree_count),
            ));

        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .child(toolbar_row)
            .child(context_row)
            .when_some(in_progress_banner, |this, banner| this.child(banner))
            .when_some(new_branch_bar, |this, bar| this.child(bar))
            .child(tab_strip)
    }

    /// 「历史」子标签：提交列表（uniform_list）+ 底部选中提交的变更文件抽屉。
    fn render_history_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let selected_hash = self.selected_commit_hash.clone();
        let selected_pair = selected_hash
            .as_ref()
            .map(|h| (h.clone(), h.chars().take(7).collect::<String>()));
        let selected_files = self.selected_commit_files.clone();
        let loading_files = self.loading_commit_files;

        let list_area: gpui::AnyElement = if self.history_loading && self.commits.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载提交历史…")
                .into_any_element()
        } else if self.commits.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("暂无提交记录"),
                )
                .into_any_element()
        } else {
            let count = self.commits.len();
            let scroll_handle = self.history_scroll_handle.clone();
            uniform_list(
                "git-history-list",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(commit) = this.commits.get(ix).cloned() else {
                                return div().h(px(HISTORY_ROW_HEIGHT)).into_any_element();
                            };
                            let is_selected =
                                this.selected_commit_hash.as_deref() == Some(commit.hash.as_str());
                            let is_head = ix == 0;
                            let hash_for_click = commit.hash.clone();
                            let commit_for_menu = commit.clone();
                            let first_ref = commit.refs.first().cloned();
                            let meta = format!("{} · {}", commit.author, commit.relative_time);

                            div()
                                .id(("git-commit-row", ix))
                                .w_full()
                                .h(px(HISTORY_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .cursor_pointer()
                                .tooltip(Tooltip::text(format!(
                                    "{} — {}\n{} · {}",
                                    commit.short_hash, commit.subject, commit.author, commit.relative_time
                                )))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.select_commit(hash_for_click.clone(), cx);
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(
                                        move |this, event: &gpui::MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.open_commit_context_menu(
                                                &commit_for_menu,
                                                event.position,
                                                window,
                                                cx,
                                            );
                                        },
                                    ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .bg(if is_selected {
                                            theme.accent.opacity(0.14)
                                        } else {
                                            theme.elevated_background.opacity(0.0)
                                        })
                                        .hover(|s| {
                                            if is_selected {
                                                s
                                            } else {
                                                s.bg(theme.text.opacity(0.06))
                                            }
                                        })
                                        .child(
                                            div()
                                                .flex_none()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .rounded_full()
                                                .bg(if is_selected || is_head {
                                                    theme.accent
                                                } else {
                                                    theme.text_subtle.opacity(0.45)
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.0))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .font_weight(if is_selected {
                                                                    gpui::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui::FontWeight::MEDIUM
                                                                })
                                                                .text_color(theme.text)
                                                                .child(commit.subject),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_none()
                                                                .px(px(5.0))
                                                                .h(px(16.0))
                                                                .rounded(px(4.0))
                                                                .bg(if is_selected {
                                                                    theme.accent.opacity(0.16)
                                                                } else {
                                                                    theme.text.opacity(0.06)
                                                                })
                                                                .flex()
                                                                .items_center()
                                                                .text_xs()
                                                                .text_color(if is_selected {
                                                                    theme.accent
                                                                } else {
                                                                    theme.text_muted
                                                                })
                                                                .child(commit.short_hash),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(5.0))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(theme.text_subtle)
                                                                .child(meta),
                                                        )
                                                        .when_some(first_ref, |this, r| {
                                                            this.child(
                                                                div()
                                                                    .flex_none()
                                                                    .max_w(px(90.0))
                                                                    .px(px(5.0))
                                                                    .h(px(16.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.accent.opacity(0.14))
                                                                    .flex()
                                                                    .items_center()
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                                    .text_color(theme.accent)
                                                                    .child(r),
                                                            )
                                                        }),
                                                ),
                                        ),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
            .when_some(selected_pair, |this, (full_hash, short)| {
                let file_count = selected_files.len();
                let drawer_epoch = self.commit_drawer_epoch;
                this.child(
                    div()
                        .flex_none()
                        .mx(px(8.0))
                        .mb(px(8.0))
                        .mt(px(4.0))
                        .max_h(px(188.0))
                        .rounded(px(8.0))
                        .bg(theme.elevated_background.opacity(0.65))
                        .flex()
                        .flex_col()
                        .with_animation(
                            ("git-commit-drawer", drawer_epoch),
                            gpui::Animation::new(Duration::from_millis(160))
                                .with_easing(gpui::ease_in_out),
                            |this, delta| {
                                this.opacity(0.2 + 0.8 * delta)
                                    .mt(px(4.0 + 8.0 * (1.0 - delta)))
                            },
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(26.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(format!("提交 {short} 变更文件 ({file_count})")),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .id("git-close-commit-detail")
                                        .w(px(18.0))
                                        .h(px(18.0))
                                        .rounded(px(5.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                                        .text_xs()
                                        .text_color(theme.text_muted)
                                        .child("×")
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.selected_commit_hash = None;
                                                this.selected_commit_files.clear();
                                                cx.notify();
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("git-commit-files-scroll")
                                .w_full()
                                .flex_1()
                                .overflow_y_scroll()
                                .px(px(4.0))
                                .pb(px(4.0))
                                .when(loading_files, |this| {
                                    this.child(
                                        div()
                                            .px(px(8.0))
                                            .py(px(6.0))
                                            .text_xs()
                                            .text_color(theme.text_subtle)
                                            .child("加载中…"),
                                    )
                                })
                                .when(!loading_files, |this| {
                                    this.children(selected_files.into_iter().enumerate().map(
                                        |(i, f)| {
                                            let badge_color = match f.status {
                                                'A' => theme.status_added,
                                                'D' => theme.status_deleted,
                                                _ => theme.status_modified,
                                            };
                                            let file_icon =
                                                file_icon_or_default(std::path::Path::new(&f.path));
                                            let diff_path = f.path.clone();
                                            let open_path = f.path.clone();
                                            let hash_for_diff = full_hash.clone();
                                            let short_for_diff = short.clone();
                                            div()
                                                .id(("git-commit-file", i))
                                                .w_full()
                                                .h(px(24.0))
                                                .px(px(6.0))
                                                .rounded(px(5.0))
                                                .flex()
                                                .items_center()
                                                .gap(px(5.0))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.text.opacity(0.07)))
                                                .tooltip(Tooltip::text(format!(
                                                    "点击查看提交差异 · {}",
                                                    f.path
                                                )))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.open_commit_file_diff(
                                                            &hash_for_diff,
                                                            &short_for_diff,
                                                            &diff_path,
                                                            cx,
                                                        );
                                                    }),
                                                )
                                                .child(
                                                    svg()
                                                        .size(px(14.0))
                                                        .flex_none()
                                                        .text_color(theme.text_muted)
                                                        .path(file_icon.path()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text)
                                                        .child(f.path),
                                                )
                                                .child(
                                                    div()
                                                        .id(("git-commit-file-open", i))
                                                        .flex_none()
                                                        .w(px(18.0))
                                                        .h(px(18.0))
                                                        .rounded(px(4.0))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.text.opacity(0.1)))
                                                        .tooltip(Tooltip::text("打开工作区文件"))
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.open_commit_file(
                                                                    &open_path,
                                                                    cx,
                                                                );
                                                            }),
                                                        )
                                                        .child(
                                                            svg()
                                                                .size(px(11.0))
                                                                .text_color(theme.text_muted)
                                                                .path(Icon::GoToFile.path()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .w(px(16.0))
                                                        .h(px(16.0))
                                                        .rounded(px(4.0))
                                                        .bg(badge_color.opacity(0.14))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(badge_color)
                                                        .child(f.status.to_string()),
                                                )
                                        },
                                    ))
                                }),
                        ),
                )
            })
    }

    /// 「贮藏」子标签：顶部一键贮藏栏 + 贮藏列表（悬停支持 Apply / Pop / Drop）。
    fn render_stash_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let has_changes = !self.file_entries.is_empty();

        let top_bar = div()
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("git-stash-push-btn")
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_xs()
                    .bg(if has_changes {
                        theme.text.opacity(0.07)
                    } else {
                        theme.text.opacity(0.03)
                    })
                    .text_color(if has_changes {
                        theme.text
                    } else {
                        theme.text_subtle
                    })
                    .when(has_changes, |this| {
                        this.cursor_pointer()
                            .hover(|s| s.bg(theme.accent).text_color(theme.accent_foreground))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.stash_push(cx);
                                }),
                            )
                    })
                    .child("贮藏当前更改"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.text_subtle)
                    .child(format!("共 {} 项", self.stashes.len())),
            );

        let list_area: gpui::AnyElement = if self.stashes.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Stack.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("没有贮藏记录"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("可将当前未提交更改暂存到贮藏栈"),
                )
                .into_any_element()
        } else {
            let count = self.stashes.len();
            let scroll_handle = self.stash_scroll_handle.clone();
            uniform_list(
                "git-stash-list",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(stash) = this.stashes.get(ix).cloned() else {
                                return div().h(px(STASH_ROW_HEIGHT)).into_any_element();
                            };
                            let is_hovered =
                                this.hovered_stash.as_deref() == Some(stash.reference.as_str());
                            let ref_hover = stash.reference.clone();
                            let ref_apply = stash.reference.clone();
                            let ref_pop = stash.reference.clone();
                            let ref_drop = stash.reference.clone();

                            let stash_btn = |id: String, icon: Icon, tip: &'static str, danger: bool| {
                                div()
                                    .id(id)
                                    .flex_none()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        if danger {
                                            s.bg(theme.error_background)
                                        } else {
                                            s.bg(theme.text.opacity(0.10))
                                        }
                                    })
                                    .tooltip(Tooltip::text(tip))
                                    .child(
                                        svg()
                                            .size(px(12.0))
                                            .text_color(if danger {
                                                theme.error
                                            } else {
                                                theme.text.opacity(0.82)
                                            })
                                            .path(icon.path()),
                                    )
                            };

                            div()
                                .id(("git-stash-row", ix))
                                .w_full()
                                .h(px(STASH_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .tooltip(Tooltip::text(format!(
                                    "{}\n{} ({})",
                                    stash.reference, stash.message, stash.relative_time
                                )))
                                .on_hover(cx.listener(move |this, hovered, _, cx| {
                                    if *hovered {
                                        this.hovered_stash = Some(ref_hover.clone());
                                    } else if this.hovered_stash.as_deref()
                                        == Some(ref_hover.as_str())
                                    {
                                        this.hovered_stash = None;
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .bg(if is_hovered {
                                            theme.text.opacity(0.06)
                                        } else {
                                            theme.elevated_background.opacity(0.0)
                                        })
                                        .child(
                                            svg()
                                                .size(px(13.0))
                                                .flex_none()
                                                .text_color(theme.text_muted)
                                                .path(Icon::Stack.path()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text)
                                                        .child(stash.message),
                                                )
                                                .child(
                                                    div()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text_subtle)
                                                        .child(format!(
                                                            "{} · {}",
                                                            stash.reference, stash.relative_time
                                                        )),
                                                ),
                                        )
                                        .when(is_hovered, |this| {
                                            this.child(
                                                div()
                                                    .flex_none()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(2.0))
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-apply-{ix}"),
                                                            Icon::Check,
                                                            "应用贮藏（保留记录）",
                                                            false,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.stash_apply(&ref_apply, cx);
                                                            }),
                                                        ),
                                                    )
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-pop-{ix}"),
                                                            Icon::GoToFile,
                                                            "弹出贮藏（应用并删除）",
                                                            false,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.stash_pop_ref(&ref_pop, cx);
                                                            }),
                                                        ),
                                                    )
                                                    .child(
                                                        stash_btn(
                                                            format!("git-stash-drop-{ix}"),
                                                            Icon::Trash,
                                                            "删除贮藏",
                                                            true,
                                                        )
                                                        .on_mouse_down(
                                                            MouseButton::Left,
                                                            cx.listener(
                                                                move |this, _, window, cx| {
                                                                    cx.stop_propagation();
                                                                    this.stash_drop(
                                                                        &ref_drop, window, cx,
                                                                    );
                                                                },
                                                            ),
                                                        ),
                                                    ),
                                            )
                                        }),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mt(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
    }

    /// 「工作树」子标签：顶部一键新建栏 + 工作树列表（点击切换、悬停移除）。
    fn render_worktrees_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let active_root = self.active_root.clone();
        let wt_count = self.worktrees.len();

        let top_bar = div()
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("git-worktree-add-btn")
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .bg(theme.text.opacity(0.07))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_xs()
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.text.opacity(0.12)))
                    .child(
                        svg()
                            .size(px(11.0))
                            .text_color(theme.text_muted)
                            .path(Icon::PlusThick.path()),
                    )
                    .child("新建工作树")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.start_new_worktree(window, cx);
                        }),
                    ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.text_subtle)
                    .child(format!("{wt_count} 个工作树")),
            );

        let new_worktree_epoch = self.new_worktree_epoch;
        let create_bar = self.creating_worktree.then(|| {
            let editor = self.new_worktree_editor.clone();
            div()
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(6.0))
                .rounded(px(8.0))
                .bg(theme.elevated_background.opacity(0.75))
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(24.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .bg(theme.panel_background.opacity(0.85))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .when_some(editor, |this, ed| this.child(EditorInput::new(&ed))),
                )
                .child(
                    div()
                        .id("git-new-worktree-confirm")
                        .flex_none()
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme.accent)
                        .text_color(theme.accent_foreground)
                        .flex()
                        .items_center()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .cursor_pointer()
                        .child("创建")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_new_worktree(cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .id("git-new-worktree-cancel")
                        .flex_none()
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.08)))
                        .text_xs()
                        .text_color(theme.text_muted)
                        .child("×")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_new_worktree(cx);
                            }),
                        ),
                )
                .with_animation(
                    ("git-new-worktree-bar", new_worktree_epoch),
                    gpui::Animation::new(Duration::from_millis(150)).with_easing(gpui::ease_in_out),
                    |this, delta| {
                        this.opacity(0.2 + 0.8 * delta)
                            .mt(px(-6.0 * (1.0 - delta)))
                    },
                )
        });

        let list_area: gpui::AnyElement = if self.worktree_loading && self.worktrees.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载工作树…")
                .into_any_element()
        } else if self.worktrees.is_empty() {
            div()
                .w_full()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(16.0))
                .child(
                    div()
                        .w(px(36.0))
                        .h(px(36.0))
                        .rounded(px(10.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(16.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("暂无工作树"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_subtle)
                        .child("点击上方「新建工作树」并行检出分支"),
                )
                .into_any_element()
        } else {
            let count = self.worktrees.len();
            let scroll = self.worktree_scroll_handle.clone();
            uniform_list(
                "git-worktree-list",
                count,
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    let theme = cx.theme().ui;
                    range
                        .map(|ix| {
                            let Some(wt) = this.worktrees.get(ix).cloned() else {
                                return div().h(px(WORKTREE_ROW_HEIGHT)).into_any_element();
                            };
                            let norm = wt.path.trim_end_matches(['/', '\\']).to_string();
                            let is_active = active_root.as_deref() == Some(norm.as_str());
                            let is_hovered =
                                this.hovered_worktree.as_deref() == Some(wt.path.as_str());
                            let title = wt.branch.clone().unwrap_or_else(|| {
                                let short: String = wt.head.chars().take(7).collect();
                                if wt.is_bare {
                                    "裸仓库 (bare)".to_string()
                                } else {
                                    format!("分离头指针 ({short})")
                                }
                            });
                            let dir_name = std::path::Path::new(&wt.path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&wt.path)
                                .to_string();
                            let hover_path = wt.path.clone();
                            let click_path = wt.path.clone();
                            let remove_path = wt.path.clone();
                            let can_remove = !wt.is_main && !is_active;

                            div()
                                .id(("git-worktree-row", ix))
                                .w_full()
                                .h(px(WORKTREE_ROW_HEIGHT))
                                .px(px(6.0))
                                .py(px(2.0))
                                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                    if *hovered {
                                        this.hovered_worktree = Some(hover_path.clone());
                                    } else if this.hovered_worktree.as_deref()
                                        == Some(hover_path.as_str())
                                    {
                                        this.hovered_worktree = None;
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .id(("git-worktree-card", ix))
                                        .w_full()
                                        .h_full()
                                        .px(px(8.0))
                                        .rounded(px(7.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .cursor_pointer()
                                        .when(is_active, |d| d.bg(theme.accent.opacity(0.12)))
                                        .when(!is_active && is_hovered, |d| {
                                            d.bg(theme.text.opacity(0.06))
                                        })
                                        .tooltip(Tooltip::text(wt.path.clone()))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                this.switch_to_worktree(click_path.clone(), cx);
                                            }),
                                        )
                                        .child(
                                            svg()
                                                .size(px(13.0))
                                                .flex_none()
                                                .text_color(if is_active {
                                                    theme.accent
                                                } else {
                                                    theme.text_muted
                                                })
                                                .path(Icon::Git.path()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .flex()
                                                .flex_col()
                                                .justify_center()
                                                .gap(px(1.0))
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.0))
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_xs()
                                                                .font_weight(if is_active {
                                                                    gpui::FontWeight::SEMIBOLD
                                                                } else {
                                                                    gpui::FontWeight::MEDIUM
                                                                })
                                                                .text_color(theme.text)
                                                                .child(title),
                                                        )
                                                        .when(wt.is_main, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.text.opacity(0.08))
                                                                    .text_xs()
                                                                    .text_color(theme.text_muted)
                                                                    .child("主"),
                                                            )
                                                        })
                                                        .when(is_active, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.accent.opacity(0.18))
                                                                    .text_xs()
                                                                    .text_color(theme.accent)
                                                                    .child("当前"),
                                                            )
                                                        })
                                                        .when(wt.is_locked, |d| {
                                                            d.child(
                                                                div()
                                                                    .flex_none()
                                                                    .px(px(4.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(theme.warning_background)
                                                                    .text_xs()
                                                                    .text_color(theme.warning)
                                                                    .child("锁定"),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_xs()
                                                        .text_color(theme.text_subtle)
                                                        .child(dir_name),
                                                ),
                                        )
                                        .when(is_hovered && can_remove, |d| {
                                            d.child(
                                                div()
                                                    .id(("git-worktree-rm", ix))
                                                    .flex_none()
                                                    .w(px(22.0))
                                                    .h(px(22.0))
                                                    .rounded(px(5.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.error_background))
                                                    .tooltip(Tooltip::text("移除工作树"))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.remove_worktree(
                                                                remove_path.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        }),
                                                    )
                                                    .child(
                                                        svg()
                                                            .size(px(12.0))
                                                            .text_color(theme.error)
                                                            .path(Icon::Trash.path()),
                                                    ),
                                            )
                                        }),
                                )
                                .into_any_element()
                        })
                        .collect()
                }),
            )
            .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
            .track_scroll(&scroll)
            .flex_1()
            .min_h_0()
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top_bar)
            .when_some(create_bar, |this, bar| this.child(bar))
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .mx(px(8.0))
                        .mb(px(6.0))
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child(list_area)
    }

    /// 底部提交卡片（macOS 柔和圆角卡片）：行内错误 + 无硬边框输入框 + 修正复选框 + 主题自适应分段提交按钮。
    fn render_commit_box(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let op_error = self.op_error.clone();
        let amend_checked = self.amend_checked;
        let committing = self.committing;
        let staged_count = self.staged_count();

        let commit_label = if committing {
            "提交中…".to_string()
        } else if amend_checked {
            "修正".to_string()
        } else if staged_count > 0 {
            format!("提交 ({staged_count})")
        } else {
            "提交".to_string()
        };

        div()
            .flex_none()
            .mx(px(8.0))
            .mb(px(8.0))
            .mt(px(4.0))
            .p(px(8.0))
            .rounded(px(10.0))
            .bg(theme.elevated_background.opacity(0.65))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .when_some(op_error, |this, err| {
                this.child(
                    div()
                        .w_full()
                        .rounded(px(6.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .bg(theme.error_background)
                        .text_xs()
                        .text_color(theme.error)
                        .child(err),
                )
            })
            .child({
                if let Some(editor) = self.commit_editor.clone() {
                    div()
                        .w_full()
                        .min_h(px(50.0))
                        .overflow_hidden()
                        .rounded(px(7.0))
                        .bg(theme.panel_background.opacity(0.8))
                        .px(px(8.0))
                        .py(px(6.0))
                        .child(EditorInput::new(&editor))
                        .into_any_element()
                } else {
                    div()
                        .id("git-commit-placeholder")
                        .w_full()
                        .min_h(px(50.0))
                        .rounded(px(7.0))
                        .bg(theme.panel_background.opacity(0.8))
                        .px(px(8.0))
                        .py(px(6.0))
                        .cursor_text()
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .child(self.commit_placeholder())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.ensure_commit_editor(window, cx);
                            }),
                        )
                        .into_any_element()
                }
            })
            // 底部操作行：左「修正」复选框，右「提交 ⌄」分段按钮。
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("git-amend-check")
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.amend_checked = !this.amend_checked;
                                    if this.amend_checked
                                        && this.commit_message(cx).trim().is_empty()
                                    {
                                        this.prefill_amend_message(cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .w(px(14.0))
                                    .h(px(14.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.0))
                                    .bg(if amend_checked {
                                        theme.accent
                                    } else {
                                        theme.text.opacity(0.1)
                                    })
                                    .when(amend_checked, |this| {
                                        this.child(
                                            svg()
                                                .size(px(10.0))
                                                .text_color(theme.accent_foreground)
                                                .path(Icon::Check.path()),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(theme.text_muted).child("修正")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_none()
                            .h(px(26.0))
                            .flex()
                            .flex_row()
                            .rounded(px(7.0))
                            .overflow_hidden()
                            .bg(if committing {
                                theme.text.opacity(0.08)
                            } else {
                                theme.accent
                            })
                            .text_color(if committing {
                                theme.text_subtle
                            } else {
                                theme.accent_foreground
                            })
                            .child(
                                div()
                                    .id("git-commit-button")
                                    .h_full()
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .when(!committing, |this| this.cursor_pointer())
                                    .child(commit_label)
                                    .when(!committing, |this| {
                                        this.on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.do_commit(CommitScope::Smart, cx);
                                            }),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(1.0))
                                    .h_full()
                                    .flex_none()
                                    .bg(theme.accent_foreground.opacity(0.25)),
                            )
                            .child(
                                div()
                                    .id("git-commit-menu")
                                    .w(px(24.0))
                                    .h_full()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .tooltip(Tooltip::text("提交选项"))
                                    .when(!committing, |this| {
                                        this.cursor_pointer()
                                            .hover(|s| s.bg(theme.text.opacity(0.12)))
                                    })
                                    .child(
                                        svg()
                                            .size(px(12.0))
                                            .text_color(theme.accent_foreground)
                                            .path(Icon::ChevronDownThick.path()),
                                    )
                                    .when(!committing, |this| {
                                        this.on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(
                                                |this, event: &gpui::MouseDownEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.open_commit_menu(
                                                        event.position,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ),
                                        )
                                    }),
                            ),
                    ),
            )
    }

    /// 分组头：统一 `LIST_ROW_HEIGHT (24px)` 高度，避免 `uniform_list` 高度错位。
    fn render_header(
        &self,
        section: Section,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let collapsed = self.collapsed.contains(&section);

        let count = self
            .file_entries
            .iter()
            .filter(|e| e.section == section)
            .count();

        let chevron_open = match &self.tree_motion {
            Some(m) if m.parent == index => m.reveal(),
            _ if !collapsed => 1.0,
            _ => 0.0,
        };
        let chevron = svg()
            .size(px(9.0))
            .flex_none()
            .text_color(theme.text_subtle.opacity(0.85))
            .path(Icon::ChevronRightThin.path())
            .with_transformation(gpui::Transformation::rotate(gpui::percentage(
                0.25 * chevron_open,
            )));

        let show_stage_all = section == Section::Changes
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_stage());
        let show_discard_all = section == Section::Changes
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_discard());
        let show_unstage_all = section == Section::Staged
            && self
                .file_entries
                .iter()
                .any(|e| e.section == section && e.can_unstage());

        let is_conflict = section == Section::Conflict;

        div()
            .id(format!("git-header-{section:?}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_section(section, cx);
                }),
            )
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(6.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .hover(|s| s.bg(theme.text.opacity(0.05)))
                    .child(
                        div()
                            .w(px(14.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(chevron),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_conflict {
                                theme.status_conflict
                            } else {
                                theme.text_muted
                            })
                            .child(section.title()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(5.0))
                            .h(px(15.0))
                            .rounded(px(7.5))
                            .bg(if is_conflict {
                                theme.status_conflict.opacity(0.14)
                            } else {
                                theme.text.opacity(0.07)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(if is_conflict {
                                theme.status_conflict
                            } else {
                                theme.text_muted
                            })
                            .child(format!("{count}")),
                    )
                    .child(div().flex_1())
                    .when(show_discard_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-discard-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("放弃全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::DiscardThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.discard_all_in(section, window, cx);
                                    }),
                                ),
                        )
                    })
                    .when(show_stage_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-stage-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("暂存全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::PlusThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.stage_all_in(section, cx);
                                    }),
                                ),
                        )
                    })
                    .when(show_unstage_all, |this| {
                        this.child(
                            div()
                                .id(format!("git-unstage-all-{section:?}"))
                                .flex_none()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.text.opacity(0.09)).text_color(theme.text))
                                .tooltip(Tooltip::text("取消暂存全部更改"))
                                .child(
                                    svg()
                                        .size(px(12.0))
                                        .text_color(theme.text.opacity(0.82))
                                        .path(Icon::MinusThick.path()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.unstage_all_in(section, cx);
                                    }),
                                ),
                        )
                    }),
            )
    }

    /// 树形视图中的目录行（统一 `24px` 高度，支持折叠与目录级批量暂存/取消暂存/放弃）。
    fn render_dir_entry(
        &self,
        dir: &GitDirEntry,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let section = dir.section;
        let path = dir.path.clone();
        let collapsed = self.collapsed_dirs.contains(&(section, path.clone()));
        let is_hovered =
            self.hovered_row == Some(HoveredRow::Dir(section, path.clone()));
        let indent = px(8.0 + dir.depth as f32 * TREE_INDENT_PX);
        let chevron_open = match &self.tree_motion {
            Some(m) if m.parent == index => m.reveal(),
            _ if !collapsed => 1.0,
            _ => 0.0,
        };
        let chevron = svg()
            .size(px(9.0))
            .flex_none()
            .text_color(theme.text_subtle.opacity(0.85))
            .path(Icon::ChevronRightThin.path())
            .with_transformation(gpui::Transformation::rotate(gpui::percentage(
                0.25 * chevron_open,
            )));

        let hover_path = path.clone();
        let toggle_path = path.clone();
        let can_stage = section == Section::Changes;
        let can_unstage = section == Section::Staged;

        let dir_action_btn = |id: String, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.10)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(12.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let outer = div()
            .id(format!("git-dir-{index}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .tooltip(Tooltip::text(path.clone()))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                let target = HoveredRow::Dir(section, hover_path.clone());
                if *hovered {
                    this.hovered_row = Some(target);
                } else if this.hovered_row.as_ref() == Some(&target) {
                    this.hovered_row = None;
                }
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.toggle_dir(section, toggle_path.clone(), cx);
                }),
            );

        let inner = div()
                    .w_full()
                    .h_full()
                    .pl(indent)
                    .pr(px(5.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .bg(if is_hovered {
                        theme.text.opacity(0.06)
                    } else {
                        theme.elevated_background.opacity(0.0)
                    })
                    .child(chevron)
                    .child(
                        svg()
                            .size(px(13.0))
                            .flex_none()
                            .text_color(theme.text_muted)
                            .path(Icon::FolderOutline.path()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_xs()
                            .text_color(theme.text_muted)
                            .child(dir.label.clone()),
                    )
                    .when(!is_hovered, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .px(px(5.0))
                                .h(px(15.0))
                                .rounded(px(7.5))
                                .bg(theme.text.opacity(0.06))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(theme.text_subtle)
                                .child(dir.file_count.to_string()),
                        )
                    })
                    .when(is_hovered, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.0))
                                .when(can_stage, |this| {
                                    let p_discard = path.clone();
                                    let p_stage = path.clone();
                                    this.child(
                                        dir_action_btn(
                                            format!("git-dir-discard-{index}"),
                                            Icon::DiscardThick,
                                            "放弃目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.discard_dir(section, &p_discard, window, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        dir_action_btn(
                                            format!("git-dir-stage-{index}"),
                                            Icon::PlusThick,
                                            "暂存目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.stage_dir(section, &p_stage, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_unstage, |this| {
                                    let p_unstage = path.clone();
                                    this.child(
                                        dir_action_btn(
                                            format!("git-dir-unstage-{index}"),
                                            Icon::MinusThick,
                                            "取消暂存目录下所有更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.unstage_dir(section, &p_unstage, cx);
                                            }),
                                        ),
                                    )
                                }),
                        )
                    });

        outer.child(inner)
    }

    /// 文件行：统一 `24px` 高度；树形视图按 depth 缩进，平铺视图内联弱化父目录；
    /// 紧凑增删统计（省略 0 侧且无定宽挤压文件名）；悬停/选中展示按分组限定的操作按钮。
    fn render_file_entry(
        &self,
        entry: &GitFileEntry,
        depth: usize,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let theme = cx.theme().ui;
        let section = entry.section;
        let path = entry.path.clone();
        let is_hovered =
            self.hovered_row == Some(HoveredRow::File(section, path.clone()));
        let is_selected = self.selected_key.as_ref() == Some(&(section, path.clone()));
        let badge_letter = entry.badge_letter();
        let badge_color = entry.badge_color(&theme);
        let entry_clone = entry.clone();
        let entry_for_menu = entry.clone();
        let show_actions = is_hovered || is_selected;

        let row_background = if is_selected {
            theme.accent.opacity(0.14)
        } else if is_hovered {
            theme.text.opacity(0.06)
        } else {
            theme.elevated_background.opacity(0.0)
        };
        let row_text = theme.text;

        let hover_path = path.clone();
        let file_icon = file_icon_or_default(std::path::Path::new(&path));
        let can_stage = entry.can_stage();
        let can_unstage = entry.can_unstage();
        let can_discard = entry.can_discard();
        let name = entry.file_name().to_string();
        let flat_parent_dir = (!self.tree_mode)
            .then(|| entry.parent_dir().map(str::to_string))
            .flatten();
        let diff_stat = self.diff_stat_for_entry(entry);
        let indent = if self.tree_mode {
            // 对齐目录标签起点（留出 chevron 宽度空间）
            px(16.0 + depth as f32 * TREE_INDENT_PX)
        } else {
            px(8.0)
        };

        let action_btn = |id: String, icon: Icon, tip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.text.opacity(0.10)).text_color(theme.text))
                .tooltip(Tooltip::text(tip))
                .child(
                    svg()
                        .size(px(12.0))
                        .text_color(theme.text.opacity(0.82))
                        .path(icon.path()),
                )
        };

        let outer = div()
            .id(format!("git-entry-{index}"))
            .w_full()
            .h(px(LIST_ROW_HEIGHT))
            .px(px(6.0))
            .py(px(1.0))
            .cursor_pointer()
            .tooltip(Tooltip::text(path.clone()))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                let target = HoveredRow::File(section, hover_path.clone());
                if *hovered {
                    this.hovered_row = Some(target);
                    this.prefetch_diff(&hover_path, cx);
                } else if this.hovered_row.as_ref() == Some(&target) {
                    this.hovered_row = None;
                }
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.open_diff(&entry_clone, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.selected_key = Some((entry_for_menu.section, entry_for_menu.path.clone()));
                    this.open_context_menu_for_entry(&entry_for_menu, event.position, window, cx);
                    cx.notify();
                }),
            );

        let inner = div()
                    .w_full()
                    .h_full()
                    .pl(indent)
                    .pr(px(5.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .bg(row_background)
                    .child(
                        svg()
                            .size(px(14.0))
                            .flex_none()
                            .text_color(if is_selected {
                                theme.accent
                            } else {
                                theme.text_muted
                            })
                            .path(file_icon.path()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .when(flat_parent_dir.is_none(), |this| this.flex_1())
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(if is_selected {
                                        gpui::FontWeight::MEDIUM
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(row_text)
                                    .child(name),
                            )
                            .when_some(flat_parent_dir, |this, dir| {
                                this.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.text_subtle)
                                        .child(dir),
                                )
                            }),
                    )
                    .when(!show_actions, |this| {
                        this.when_some(diff_stat, |this, stat| {
                            this.when(stat.added > 0 || stat.deleted > 0, |this| {
                                this.child(
                                    // 紧凑增删统计：省略 0 侧且不设固定宽度，避免窄侧栏挤压文件名。
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_xs()
                                        .when(stat.added > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_color(theme.status_added)
                                                    .child(format!("+{}", stat.added)),
                                            )
                                        })
                                        .when(stat.deleted > 0, |this| {
                                            this.child(
                                                div()
                                                    .text_color(theme.status_deleted)
                                                    .child(format!("-{}", stat.deleted)),
                                            )
                                        }),
                                )
                            })
                        })
                        .child(
                            div()
                                .flex_none()
                                .w(px(16.0))
                                .h(px(16.0))
                                .rounded(px(4.0))
                                .bg(badge_color.opacity(0.14))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(badge_color)
                                .child(badge_letter.to_string()),
                        )
                    })
                    .when(show_actions, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.0))
                                .child(
                                    action_btn(
                                        format!("git-row-open-{index}"),
                                        Icon::GoToFile,
                                        "打开文件",
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener({
                                            let entry = entry.clone();
                                            move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.open_file(&entry, cx);
                                            }
                                        }),
                                    ),
                                )
                                .when(can_discard, |this| {
                                    let entry = entry.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-discard-{index}"),
                                            Icon::DiscardThick,
                                            "放弃更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.discard_file(&entry, window, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_stage, |this| {
                                    let p = path.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-stage-{index}"),
                                            Icon::PlusThick,
                                            "暂存更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.stage_file(&p, cx);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_unstage, |this| {
                                    let p = path.clone();
                                    this.child(
                                        action_btn(
                                            format!("git-row-unstage-{index}"),
                                            Icon::MinusThick,
                                            "取消暂存更改",
                                        )
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.unstage_file(&p, cx);
                                            }),
                                        ),
                                    )
                                }),
                        )
                    });

        outer.child(inner)
    }
}

impl Render for GitPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        self.sync_selects(window, cx);

        if self
            .tree_motion
            .as_ref()
            .is_some_and(|m| m.done() || m.parent >= self.entries.len())
        {
            self.tree_motion = None;
        }
        if self.tree_motion.is_some() {
            window.request_animation_frame();
        }

        if let Some(editor) = self.commit_editor.clone() {
            let want = self.commit_placeholder();
            if editor.read(cx).placeholder.as_ref() != want.as_str() {
                cx.update_entity(&editor, |s, cx| {
                    s.set_placeholder(want, window, cx);
                });
            }
        }

        if self.loading && self.entries.is_empty() && self.repo.is_none() {
            return div()
                .w_full()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_subtle)
                .child("加载中…")
                .into_any_element();
        }

        if self.repo.is_none() {
            let message = self
                .repo_error
                .clone()
                .unwrap_or_else(|| "当前文件夹不是 Git 仓库".to_string());
            let initializing = self.initializing;
            let op_error = self.op_error.clone();
            return div()
                .w_full()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .px(px(20.0))
                .child(
                    div()
                        .w(px(40.0))
                        .h(px(40.0))
                        .rounded(px(11.0))
                        .bg(theme.text.opacity(0.05))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .size(px(18.0))
                                .text_color(theme.text_muted)
                                .path(Icon::Git.path()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(message),
                )
                .when_some(op_error, |this, err| {
                    this.child(
                        div()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme.error_background)
                            .text_xs()
                            .text_color(theme.error)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .id("git-init-repo")
                        .mt(px(4.0))
                        .px(px(14.0))
                        .h(px(28.0))
                        .flex()
                        .items_center()
                        .rounded(px(7.0))
                        .bg(if initializing {
                            theme.text.opacity(0.08)
                        } else {
                            theme.accent
                        })
                        .text_color(if initializing {
                            theme.text_subtle
                        } else {
                            theme.accent_foreground
                        })
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .when(!initializing, |this| this.cursor_pointer())
                        .child(if initializing {
                            "初始化中…".to_string()
                        } else {
                            "初始化 Git 仓库".to_string()
                        })
                        .when(!initializing, |this| {
                            this.on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.init_repo(cx);
                                }),
                            )
                        }),
                )
                .child(
                    div()
                        .id("git-empty-refresh")
                        .px(px(12.0))
                        .h(px(24.0))
                        .flex()
                        .items_center()
                        .rounded(px(6.0))
                        .text_color(theme.text_muted)
                        .text_xs()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.text.opacity(0.07)).text_color(theme.text))
                        .child("重新检测")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if let Some(p) = this.workspace_path.clone() {
                                    let (is_local, ssh, fs) = (
                                        this.is_local,
                                        this.ssh_config.clone(),
                                        this.filesystem.clone(),
                                    );
                                    this.workspace_path = None;
                                    this.set_workspace_path(p, is_local, ssh, fs, cx);
                                }
                            }),
                        ),
                )
                .into_any_element();
        }

        let menu_overlay = self.render_context_menu_overlay();

        let body: gpui::AnyElement = match self.active_tab {
            GitPanelTab::Changes => {
                let list_element: gpui::AnyElement = if self.entries.is_empty() {
                    let sync_hint =
                        match (self.branch_name.as_deref(), self.branch_status.as_ref()) {
                            (Some(branch), Some((ahead, behind, Some(_))))
                                if *ahead > 0 || *behind > 0 =>
                            {
                                format!("分支 {branch} · ↑{ahead} ↓{behind}")
                            }
                            (Some(branch), Some((0, 0, Some(_)))) => {
                                format!("分支 {branch} · 与上游同步")
                            }
                            (Some(branch), _) => format!("当前分支 {branch}"),
                            _ => "暂无未提交更改".to_string(),
                        };
                    div()
                        .w_full()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .px(px(16.0))
                        .child(
                            div()
                                .w(px(36.0))
                                .h(px(36.0))
                                .rounded(px(10.0))
                                .bg(theme.text.opacity(0.05))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .size(px(16.0))
                                        .text_color(theme.text_muted)
                                        .path(Icon::Check.path()),
                                ),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child("工作区干净"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.text_subtle)
                                .child(sync_hint),
                        )
                        .into_any_element()
                } else {
                    let entry_count = self.entries.len();
                    let removed_len = self.tree_motion.as_ref().map_or(0, |m| m.removed.len());
                    let total_rows = entry_count + removed_len;
                    let scroll_handle = self.scroll_handle.clone();

                    uniform_list(
                        "git-panel-list",
                        total_rows,
                        cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                            let render_entry = |this: &GitPanel, entry: &GitListEntry, ix: usize, cx: &mut Context<GitPanel>| -> gpui::AnyElement {
                                match entry {
                                    GitListEntry::Header(section) => {
                                        this.render_header(*section, ix, cx).into_any_element()
                                    }
                                    GitListEntry::Dir(dir) => {
                                        this.render_dir_entry(dir, ix, cx).into_any_element()
                                    }
                                    GitListEntry::File { entry, depth } => this
                                        .render_file_entry(entry, *depth, ix, cx)
                                        .into_any_element(),
                                }
                            };

                            let motion = this.tree_motion.clone();
                            let Some((block_start, block_end, reveal, hidden, removed)) = motion
                                .as_ref()
                                .map(|m| {
                                    let (s, e) = m.block();
                                    (s, e, m.reveal(), m.hidden(), m.removed.as_slice())
                                })
                            else {
                                return range
                                    .map(|ix| {
                                        let Some(entry) = this.entries.get(ix).cloned() else {
                                            return div().h(px(LIST_ROW_HEIGHT)).into_any_element();
                                        };
                                        render_entry(this, &entry, ix, cx)
                                    })
                                    .collect();
                            };

                            let total = this.entries.len() + removed.len();
                            let visible_h = reveal * (block_end - block_start) as f32 * LIST_ROW_HEIGHT;
                            let slot_entry = |this: &GitPanel, v: usize| -> Option<(GitListEntry, usize)> {
                                if !removed.is_empty() && v >= block_start {
                                    if v < block_end {
                                        Some((removed.get(v - block_start)?.clone(), v))
                                    } else {
                                        let real_ix = v - removed.len();
                                        Some((this.entries.get(real_ix)?.clone(), real_ix))
                                    }
                                } else {
                                    Some((this.entries.get(v)?.clone(), v))
                                }
                            };

                            let last_slot = range.end.saturating_sub(1);
                            let mut out = Vec::with_capacity(range.len());
                            for v in range.clone() {
                                let base = if let Some((entry, ix)) = slot_entry(this, v) {
                                    let row_el = render_entry(this, &entry, ix, cx);
                                    if (block_start..block_end).contains(&v) {
                                        let local_y = (v - block_start) as f32 * LIST_ROW_HEIGHT;
                                        let clip_h = (visible_h - local_y).clamp(0.0, LIST_ROW_HEIGHT);
                                        div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .child(
                                                div()
                                                    .w_full()
                                                    .h(px(clip_h))
                                                    .overflow_hidden()
                                                    .child(row_el),
                                            )
                                            .into_any_element()
                                    } else if v >= block_end {
                                        div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .relative()
                                            .child(
                                                div()
                                                    .absolute()
                                                    .left_0()
                                                    .right_0()
                                                    .top(px(-hidden))
                                                    .h(px(LIST_ROW_HEIGHT))
                                                    .child(row_el),
                                            )
                                            .into_any_element()
                                    } else {
                                        row_el
                                    }
                                } else {
                                    div().w_full().h(px(LIST_ROW_HEIGHT)).into_any_element()
                                };

                                if v == last_slot && hidden > 0.5 {
                                    let extra = (hidden / LIST_ROW_HEIGHT).ceil() as usize;
                                    let first_tail = range.end.max(block_end);
                                    let last_tail = (range.end + extra).min(total);
                                    if first_tail < last_tail {
                                        let mut wrapper = div()
                                            .w_full()
                                            .h(px(LIST_ROW_HEIGHT))
                                            .relative()
                                            .child(base);
                                        for tail_v in first_tail..last_tail {
                                            if let Some((entry, ix)) = slot_entry(this, tail_v) {
                                                let row_el = render_entry(this, &entry, ix, cx);
                                                let top_rel =
                                                    (tail_v as f32 - v as f32) * LIST_ROW_HEIGHT - hidden;
                                                wrapper = wrapper.child(
                                                    div()
                                                        .absolute()
                                                        .left_0()
                                                        .right_0()
                                                        .top(px(top_rel))
                                                        .h(px(LIST_ROW_HEIGHT))
                                                        .child(row_el),
                                                );
                                            }
                                        }
                                        out.push(wrapper.into_any_element());
                                        continue;
                                    }
                                }

                                out.push(base);
                            }
                            out
                        }),
                    )
                    .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
                    .track_scroll(&scroll_handle)
                    .flex_1()
                    .min_h_0()
                    .into_any_element()
                };

                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .py(px(2.0))
                            .child(list_element),
                    )
                    .child(self.render_commit_box(cx))
                    .into_any_element()
            }
            GitPanelTab::History => self.render_history_tab(cx).into_any_element(),
            GitPanelTab::Stash => self.render_stash_tab(cx).into_any_element(),
            GitPanelTab::Worktrees => self.render_worktrees_tab(cx).into_any_element(),
        };

        let tab_anim_epoch = self.tab_anim_epoch;
        let slide_dir: f32 = if self.active_tab.order() >= self.prev_tab.order() {
            1.0
        } else {
            -1.0
        };
        let animated_body: gpui::AnyElement = if tab_anim_epoch > 0 {
            div()
                .id(("git-tab-body", tab_anim_epoch))
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(body)
                .with_animation(
                    ("git-tab-body-anim", tab_anim_epoch),
                    gpui::Animation::new(Duration::from_millis(160))
                        .with_easing(gpui::ease_in_out),
                    move |this, delta| {
                        this.opacity(0.25 + 0.75 * delta)
                            .ml(px(slide_dir * 10.0 * (1.0 - delta)))
                    },
                )
                .into_any_element()
        } else {
            body
        };

        div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .child(self.render_top_header(cx))
            .child(animated_body)
            .when_some(menu_overlay, |this, overlay| this.child(overlay))
            .into_any_element()
    }
}
