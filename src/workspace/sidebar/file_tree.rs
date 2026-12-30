//! 文件树：与终端会话 / Git 面板的接线（订阅、状态绑定）与页面渲染。

use super::*;

/// 把 GitPanel 的状态快照推给文件树着色（含被 `.gitignore` 忽略的路径）。
fn push_git_status(
    git_panel: &gpui::Entity<crate::sidebar_view::git_panel::GitPanel>,
    file_tree: &gpui::Entity<SidebarFileTree>,
    cx: &mut gpui::App,
) {
    let snapshots = {
        let panel = git_panel.read(cx);
        panel.status_snapshots()
    };
    file_tree.update(cx, |tree, cx| {
        tree.set_git_status_repositories(snapshots, cx)
    });
}

impl MacosSidebar {
    fn subscribe_file_tree_to_terminal(
        &mut self,
        terminal_view: &Entity<TerminalView>,
        file_tree: Entity<SidebarFileTree>,
        cx: &mut Context<Self>,
    ) {
        let sub = cx.subscribe(
            terminal_view,
            move |this, subscribed_tv, event: &crate::terminal_view::terminal_view::Event, cx| {
                let should_sync = matches!(
                    event,
                    crate::terminal_view::terminal_view::Event::WorkingDirectoryChanged
                        | crate::terminal_view::terminal_view::Event::TitleChanged
                );
                if !should_sync {
                    return;
                }
                if this.file_tree_terminal_view.as_ref() != Some(&subscribed_tv) {
                    return;
                }
                let state = subscribed_tv.read(cx).session_state(cx);
                let (cwd, target_label) = state.file_tree_target();
                if cwd.as_deref() == Some(file_tree.read(cx).root_path()) {
                    return;
                }
                this.file_tree_target_label = Some(target_label);
                file_tree.update(cx, |tree, cx| {
                    tree.open_path(cwd, cx);
                });
                cx.notify();
                this.notify_app_window(cx);
            },
        );
        self.file_tree_subscription = Some(sub);
    }

    fn subscribe_file_tree_events(
        &mut self,
        file_tree: Entity<SidebarFileTree>,
        cx: &mut Context<Self>,
    ) {
        self.file_tree_event_subscription.take();
        let sub = cx.subscribe(
            &file_tree,
            move |this, _emitter, event: &FileTreeEvent, cx| match event {
                FileTreeEvent::OpenFile { path, ssh_config } => {
                    cx.emit(SidebarEvent::OpenFile {
                        path: path.clone(),
                        ssh_config: ssh_config.clone(),
                    });
                }
                FileTreeEvent::PreviewFile { path, ssh_config } => {
                    cx.emit(SidebarEvent::PreviewFile {
                        path: path.clone(),
                        ssh_config: ssh_config.clone(),
                    });
                }
                FileTreeEvent::StartTransfer { request } => {
                    cx.emit(SidebarEvent::StartTransfer {
                        request: Box::new((**request).clone()),
                    });
                }
                FileTreeEvent::PathRenamed {
                    from,
                    to,
                    ssh_config,
                } => {
                    cx.emit(SidebarEvent::PathRenamed {
                        from: from.clone(),
                        to: to.clone(),
                        ssh_config: ssh_config.clone(),
                    });
                }
                FileTreeEvent::PathRemoved { path, ssh_config } => {
                    cx.emit(SidebarEvent::PathRemoved {
                        path: path.clone(),
                        ssh_config: ssh_config.clone(),
                    });
                }
                FileTreeEvent::RootChanged => {
                    this.ensure_git_panel(cx);
                    this.ensure_file_search_panel(cx);
                }
                FileTreeEvent::LocateActiveFile => {
                    cx.emit(SidebarEvent::LocateActiveFile);
                }
                FileTreeEvent::FocusActiveTerminal => {
                    cx.emit(SidebarEvent::FocusActiveTerminal);
                }
                FileTreeEvent::CompareFiles {
                    left,
                    right,
                    ssh_config,
                } => {
                    cx.emit(SidebarEvent::CompareFiles {
                        left: left.clone(),
                        right: right.clone(),
                        ssh_config: ssh_config.clone(),
                    });
                }
                FileTreeEvent::OpenInTerminal {
                    path,
                    ssh_config,
                    run_script,
                } => {
                    cx.emit(SidebarEvent::OpenInTerminal {
                        path: path.clone(),
                        ssh_config: ssh_config.clone(),
                        run_script: *run_script,
                    });
                }
                FileTreeEvent::FindInFolder { path } => {
                    this.ensure_file_search_panel(cx);
                    if let Some(panel) = &this.file_search_panel {
                        panel.update(cx, |panel, cx| {
                            panel.set_root(Some(path.clone()), cx);
                            panel.request_focus(cx);
                        });
                    }
                    this.file_tree_panel_tabs.select(FileTreePanel::Search);
                    cx.notify();
                }
            },
        );
        self.file_tree_event_subscription = Some(sub);
    }

    pub(crate) fn set_file_tree_view(
        &mut self,
        view: Entity<SidebarFileTree>,
        target_label: String,
        terminal_view: Option<Entity<TerminalView>>,
        cx: &mut Context<Self>,
    ) {
        self.file_tree_subscription.take();
        if let Some(old_tree) = self.file_tree_view.take() {
            old_tree.update(cx, |tree, cx| tree.cleanup(cx));
        }
        self.file_tree_terminal_view = terminal_view.clone();

        if let Some(tv) = &terminal_view {
            self.subscribe_file_tree_to_terminal(tv, view.clone(), cx);
        }

        self.subscribe_file_tree_events(view.clone(), cx);

        self.file_tree_view = Some(view);
        self.file_tree_target_label = Some(target_label);
        self.current_view = SidebarView::FileTree;
        self.ensure_git_panel(cx);
        self.ensure_file_search_panel(cx);
        cx.notify();
        let app_window = self.app_window.clone();
        cx.defer(move |cx| {
            if let Some(aw) = &app_window {
                aw.update(cx, |_, cx| cx.notify()).ok();
            }
        });
    }

    /// 确保文件名搜索面板已创建，并让它指向当前文件树的根目录。
    ///
    /// 与 `ensure_git_panel` 同款生命周期：懒建 + 根变化时同步。
    /// 只支持本地根：遍历走 `ignore` 的本地 walker，远程仓库要经 SFTP
    /// 逐目录列，成本与本地不在一个量级。
    fn ensure_file_search_panel(&mut self, cx: &mut Context<Self>) {
        if self.file_search_panel.is_none() {
            let panel = cx.new(|_| crate::sidebar_view::file_search_panel::FileSearchPanel::new());
            self.file_search_panel = Some(panel);
        }

        let Some(ref search_panel) = self.file_search_panel else {
            return;
        };
        let Some(ref file_tree) = self.file_tree_view else {
            return;
        };

        let root = {
            let tree = file_tree.read(cx);
            tree.is_local().then(|| tree.root_path().to_path_buf())
        };

        // 事件转发：命中行点击 → 打开文件。
        if self.file_search_panel_subscription.is_none() {
            let sub = cx.subscribe(
                search_panel,
                |this, _, event: &crate::sidebar_view::file_search_panel::FileSearchEvent, cx| {
                    match event {
                        crate::sidebar_view::file_search_panel::FileSearchEvent::OpenFile {
                            path,
                        } => {
                            cx.emit(SidebarEvent::OpenFile {
                                path: path.clone(),
                                ssh_config: None,
                            });
                        }
                    }
                    let _ = this;
                },
            );
            self.file_search_panel_subscription = Some(sub);
        }

        search_panel.update(cx, |panel, cx| {
            panel.set_root(root, cx);
        });
    }

    /// 确保 Git 面板已创建，并让它指向当前文件树的 workspace 路径。
    ///
    /// 首次调用会创建面板并建立文件监视订阅；路径变化时重建订阅；
    /// 路径相同时保持现有订阅不动。
    fn ensure_git_panel(&mut self, cx: &mut Context<Self>) {
        if self.git_panel.is_none() {
            let git_panel = cx.new(crate::sidebar_view::git_panel::GitPanel::new);
            self.git_panel = Some(git_panel);
        }

        let Some(ref git_panel) = self.git_panel else {
            return;
        };
        let Some(ref file_tree) = self.file_tree_view else {
            return;
        };

        let (workspace_path, is_local, ssh_config, filesystem) = {
            let tree = file_tree.read(cx);
            (
                tree.root_path().to_path_buf(),
                tree.is_local(),
                tree.ssh_config().cloned(),
                if tree.is_local() {
                    None
                } else {
                    Some(tree.filesystem().clone())
                },
            )
        };
        git_panel.update(cx, |panel, cx| {
            panel.set_workspace_path(workspace_path, is_local, ssh_config, filesystem, cx);
        });

        // 快照就绪时立即同步一次文件树着色（之后由 StatusChanged 事件驱动）。
        push_git_status(git_panel, file_tree, cx);

        // 订阅 Git 面板事件（OpenDiff 等）转发给侧边栏
        self.git_panel_subscription.take();
        let sub = cx.subscribe(
            git_panel,
            |this, _, event: &crate::sidebar_view::git_panel::GitPanelEvent, cx| match event {
                crate::sidebar_view::git_panel::GitPanelEvent::OpenAllChanges { repo } => {
                    cx.emit(SidebarEvent::OpenAllChanges { repo: repo.clone() });
                }
                crate::sidebar_view::git_panel::GitPanelEvent::OpenCommitDiff {
                    hash,
                    short_hash,
                    path,
                    repo,
                } => {
                    cx.emit(SidebarEvent::OpenCommitDiff {
                        hash: hash.clone(),
                        short_hash: short_hash.clone(),
                        path: path.clone(),
                        repo: repo.clone(),
                    });
                }
                crate::sidebar_view::git_panel::GitPanelEvent::OpenDiffLoading {
                    path,
                    repo,
                    staged,
                } => {
                    // Forward instantly; DiffView fetches content in background.
                    cx.emit(SidebarEvent::OpenDiffLoading {
                        path: path.clone(),
                        repo: repo.clone(),
                        staged: *staged,
                    });
                }
                crate::sidebar_view::git_panel::GitPanelEvent::OpenFile { path, ssh_config } => {
                    cx.emit(SidebarEvent::OpenFile {
                        path: path.clone(),
                        // 两层都是 `Box`，无需再包一次。
                        ssh_config: ssh_config.clone(),
                    });
                }
                crate::sidebar_view::git_panel::GitPanelEvent::StatusChanged => {
                    // 状态列表刷新：推送快照给文件树着色（新增绿/修改蓝/冲突橙红）。
                    if let (Some(tree), Some(panel)) =
                        (this.file_tree_view.clone(), this.git_panel.clone())
                    {
                        push_git_status(&panel, &tree, cx);
                    }
                }
                crate::sidebar_view::git_panel::GitPanelEvent::StageFile { path }
                | crate::sidebar_view::git_panel::GitPanelEvent::UnstageFile { path }
                | crate::sidebar_view::git_panel::GitPanelEvent::DiscardFile { path } => {
                    // 暂存区变了：该文件的 HEAD → 工作区 diff 需要重算，
                    // 正在编辑该文件的标签页要刷新行标记。
                    cx.emit(SidebarEvent::GitIndexChanged { path: path.clone() });
                }
                crate::sidebar_view::git_panel::GitPanelEvent::CommitDone => {
                    cx.emit(SidebarEvent::GitCommitDone);
                }
                crate::sidebar_view::git_panel::GitPanelEvent::RepoChanged => {
                    cx.emit(SidebarEvent::GitRepoChanged);
                }
                crate::sidebar_view::git_panel::GitPanelEvent::OperationFailed { message } => {
                    cx.emit(SidebarEvent::GitOperationFailed {
                        message: message.clone(),
                    });
                }
            },
        );
        self.git_panel_subscription = Some(sub);
    }

    /// 懒创建 Git 提交输入框（需要 Window；在 Git Tab 选中等有窗口的回调中调用）。
    pub fn ensure_git_commit_editor(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.ensure_git_panel(cx);
        self.ensure_file_search_panel(cx);
        if let Some(ref panel) = self.git_panel {
            panel.update(cx, |p, cx| p.ensure_commit_editor(window, cx));
        }
    }

    /// 将文件树切换到指定终端。路径+后端相同时复用现有树（仅切换订阅），否则重建。
    pub fn set_terminal_file_tree(
        &mut self,
        terminal_view: Entity<TerminalView>,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let (path, display_name, is_local, ssh_config) = {
            let state = terminal_view.read(cx).session_state(cx);
            let (p, d) = state.file_tree_target();
            (p, d, state.is_local(), state.ssh_config().cloned())
        };

        // 同一终端实例 → 跳过
        if self.file_tree_terminal_view.as_ref() == Some(&terminal_view) {
            return;
        }

        // 获取旧的文件树标识符
        let old_file_tree_key = self.get_current_file_tree_key(cx);

        // 路径+后端一致 → 复用（仅切换订阅）
        if let Some(ref path) = path
            && let Some(tree) = &self.file_tree_view
            && tree
                .read(cx)
                .matches_location(path, is_local, ssh_config.as_ref())
        {
            self.file_tree_subscription.take();
            self.file_tree_terminal_view = Some(terminal_view.clone());
            self.subscribe_file_tree_to_terminal(&terminal_view, tree.clone(), cx);
            self.file_tree_target_label = Some(display_name);
            self.ensure_git_panel(cx);
            self.ensure_file_search_panel(cx);

            // 文件树 key 发生变化时才触发编辑器状态保存/恢复
            let new_key =
                crate::editor::FileTreeKey::new(Some(path.clone()), is_local, ssh_config.clone());
            if old_file_tree_key != Some(new_key.clone()) {
                let app_window = self.app_window.clone();
                let window_handle = window.window_handle();
                cx.defer(move |cx| {
                    if let Some(aw) = &app_window {
                        cx.update_window(window_handle, |_view, window, cx| {
                            aw.update(cx, |this, cx| {
                                this.on_file_tree_switched(old_file_tree_key, new_key, window, cx);
                            })
                            .ok();
                        })
                        .ok();
                    }
                });
            }

            cx.notify();
            return;
        }

        // 不同 → 重建
        let (backend, requested_path): (Arc<dyn FileSystem>, Option<PathBuf>) = if !is_local {
            if let Some(config) = ssh_config.clone() {
                let p = path
                    .as_ref()
                    .map(|p| PathBuf::from(p.to_string_lossy().to_string()));
                (Arc::new(RemoteFileSystem::new(config)), p)
            } else {
                log::error!("非本地文件树但缺少 SSH 配置，退化为本地");
                (Arc::new(LocalFileSystem), path.clone())
            }
        } else {
            (Arc::new(LocalFileSystem), path.clone())
        };
        let file_tree = cx.new(|cx| {
            let mut tree = SidebarFileTree::new(cx, backend, requested_path);
            tree.open_path(path.clone(), cx);
            tree
        });

        // 共享缓存引用由 SidebarFileTree 构造时 acquire、Drop 时 release，无需手动管理。
        self.file_tree_subscription.take();
        if let Some(old) = self.file_tree_view.take() {
            // 旧树保存展开状态并释放 watcher/订阅；缓存引用随实体 Drop 归还，
            // 归零后进入保温期，切回同一服务器时可直接复用。
            old.update(cx, |t, cx| t.cleanup(cx));
        }
        self.file_tree_terminal_view = Some(terminal_view.clone());
        self.subscribe_file_tree_to_terminal(&terminal_view, file_tree.clone(), cx);
        self.subscribe_file_tree_events(file_tree.clone(), cx);
        self.file_tree_view = Some(file_tree);
        self.file_tree_target_label = Some(display_name);
        self.current_view = SidebarView::FileTree;

        self.ensure_git_panel(cx);
        self.ensure_file_search_panel(cx);

        // 触发编辑器状态保存/恢复
        let new_key = crate::editor::FileTreeKey::new(path, is_local, ssh_config);
        let app_window = self.app_window.clone();
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            if let Some(aw) = &app_window {
                cx.update_window(window_handle, |_view, window, cx| {
                    aw.update(cx, |this, cx| {
                        this.on_file_tree_switched(old_file_tree_key, new_key, window, cx);
                    })
                    .ok();
                })
                .ok();
            }
        });

        cx.notify();
    }

    /// 获取当前文件树的标识符
    fn get_current_file_tree_key(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<crate::editor::FileTreeKey> {
        let terminal_view = self.file_tree_terminal_view.as_ref()?;
        let state = terminal_view.read(cx).session_state(cx);
        let (path, _display_name) = state.file_tree_target();
        Some(crate::editor::FileTreeKey::new(
            path,
            state.is_local(),
            state.ssh_config().cloned(),
        ))
    }

    /// 轻量版：仅切换侧边栏到文件树页面，不设订阅、不创建实体。
    /// 从 listener 回调中直接调用（无需 Context<Self>），然后通过 AppWindow 触发重绘。
    pub fn show_file_tree_page(&mut self) {
        self.current_view = SidebarView::FileTree;
        self.file_tree_target_label = None;
    }

    pub(super) fn render_file_tree_content(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().ui;

        let header = div()
            .w_full()
            .h(px(36.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .pl(px(4.0))
            .pr(px(SIDEBAR_CONTENT_INSET + 4.0))
            .mb(px(8.0))
            .child(
                round_icon_button(theme, Icon::ChevronLeft, 8.0).on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _window, cx| {
                        this.handle_item_select("__back", cx);
                        this.notify_app_window(cx);
                    }),
                ),
            )
            .child(self.render_file_tree_panel_tabs(cx));

        let content_element: gpui::AnyElement = match self.file_tree_panel_tabs.current {
            FileTreePanel::Files => {
                let file_tree_content = self
                    .file_tree_view
                    .clone()
                    .map(|view| {
                        div()
                            .w_full()
                            .h_full()
                            .pr(px(SIDEBAR_FILE_TREE_RIGHT_INSET))
                            .child(view)
                    })
                    .unwrap_or_else(|| div().w_full().h_full());
                file_tree_content.into_any_element()
            }
            FileTreePanel::Search => {
                if let Some(ref search_panel) = self.file_search_panel {
                    div()
                        .w_full()
                        .h_full()
                        .pr(px(SIDEBAR_CONTENT_INSET))
                        .child(search_panel.clone())
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .h_full()
                        .pr(px(SIDEBAR_CONTENT_INSET))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .child("搜索")
                        .into_any_element()
                }
            }
            FileTreePanel::Git => {
                if let Some(ref git_panel) = self.git_panel {
                    div()
                        .w_full()
                        .h_full()
                        .pr(px(SIDEBAR_CONTENT_INSET))
                        .child(git_panel.clone())
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .h_full()
                        .pr(px(SIDEBAR_CONTENT_INSET))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.text_subtle)
                        .child("Git")
                        .into_any_element()
                }
            }
        };

        let panel_order = |panel: &FileTreePanel| -> i32 {
            match panel {
                FileTreePanel::Files => 0,
                FileTreePanel::Search => 1,
                FileTreePanel::Git => 2,
            }
        };
        let anim_epoch = self.file_tree_panel_tabs.anim_epoch;
        let slide_dir: f32 = if panel_order(&self.file_tree_panel_tabs.current)
            >= panel_order(&self.file_tree_panel_tabs.prev)
        {
            1.0
        } else {
            -1.0
        };

        let animated_content: gpui::AnyElement = if anim_epoch > 0 {
            div()
                .id(("sidebar-panel-content", anim_epoch))
                .w_full()
                .h_full()
                .child(content_element)
                .with_animation(
                    ("sidebar-panel-content-anim", anim_epoch),
                    Animation::new(Duration::from_millis(170)).with_easing(ease_in_out),
                    move |this, delta| {
                        this.opacity(0.25 + 0.75 * delta)
                            .ml(px(slide_dir * 10.0 * (1.0 - delta)))
                    },
                )
                .into_any_element()
        } else {
            content_element
        };

        // 侧栏留白保持原样（内容不能贴到圆角边框上）。滚动条的贴边由
        // `SidebarFileTree` 自己在最外层处理。
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(animated_content),
            )
    }

    /// 文件树的纵向/横向滚动条（画在侧栏 `inner` 层）。
    ///
    /// 为什么不画在文件树内部：侧栏内容区有 `pr(12)` / `pb(16)` 留白，内部
    /// 覆盖层就永远离面板边界差这一整段；而 GPUI 的 flex 布局不允许用负
    /// margin 把元素撑出父内容区。挂在 `inner` 上时，绝对定位的 `right`/
    /// `bottom` 是相对**边框盒内侧**量的（父级 padding 不参与，有测试固定），
    /// 因此直接给 `SIDEBAR_SCROLLBAR_GAP` 就贴在面板边界内侧。
    pub(super) fn render_file_tree_scrollbars(
        &self,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        if self.file_tree_panel_tabs.current != FileTreePanel::Files {
            return Vec::new();
        }
        let Some(tree) = self.file_tree_view.clone() else {
            return Vec::new();
        };
        let theme = cx.theme().ui;
        let bar = crate::editor::markdown_live::scrollbar::BAR_THICKNESS;
        let tree = tree.read(cx);
        // 绝对定位的 `right`/`bottom` 是相对**边框盒内侧**量的，父级的
        // `padding`（`pr(12)` / `pb(16)`）对它完全不起作用（实测：300px 宽的
        // 盒子里 `right: 0` 落在 x=294，padding 未参与）。因此这里直接用
        // `gap`，不需要再补偿留白——早先按 `-(inset - gap)` 算，会把滚动条推到
        // 盒子外面去，表现就是「完全看不见」。
        let v = div()
            .id("file-tree-vscroll-bar")
            .debug_selector(|| "file-tree-vscroll-bar".to_string())
            .absolute()
            .top(px(0.))
            .bottom(px(SIDEBAR_SCROLLBAR_GAP))
            .right(px(SIDEBAR_SCROLLBAR_GAP))
            .w(bar)
            .child(
                crate::editor::markdown_live::scrollbar::scroll_bar_with_viewport(
                    gpui::Axis::Vertical,
                    tree.vertical_scrollbar_state(),
                    tree.vertical_scroll_handle(),
                    theme.border.opacity(0.7),
                    theme.border_strong,
                    false,
                    // 视口长度取 `uniform_list` 自己的高度：条带画在侧栏层，
                    // canvas 高度是整个侧栏，与列表视口不同。
                    Some(|handle: &gpui::ScrollHandle| handle.bounds().size.height),
                ),
            )
            .into_any_element();
        let h = div()
            .id("file-tree-hscroll-bar")
            .debug_selector(|| "file-tree-hscroll-bar".to_string())
            .absolute()
            .left(px(0.))
            .right(px(SIDEBAR_SCROLLBAR_GAP))
            // 贴的是**侧栏面板**（`inner`，就是那块圆角玻璃）的底边，不是窗口
            // 底边。`inner` 是 `padded` 的子元素，而 `padded` 有 `pb(8)`，所以
            // `inner` 的底边本来就在窗口底边上方 8px——这里只需留 `gap`，不能
            // 再去抵那 8px，否则滚动条会被推到面板外面（贴在窗口边上）。
            .bottom(px(SIDEBAR_SCROLLBAR_GAP))
            .h(bar)
            .child(
                crate::editor::markdown_live::scrollbar::scroll_bar_with_viewport(
                    gpui::Axis::Horizontal,
                    tree.horizontal_scrollbar_state(),
                    tree.horizontal_scroll_handle(),
                    theme.border.opacity(0.7),
                    theme.border_strong,
                    true,
                    Some(|handle: &gpui::ScrollHandle| handle.bounds().size.width),
                ),
            )
            .into_any_element();
        vec![v, h]
    }

    fn render_file_tree_panel_tabs(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().ui;
        let current = &self.file_tree_panel_tabs.current;
        let prev = &self.file_tree_panel_tabs.prev;
        let anim_epoch = self.file_tree_panel_tabs.anim_epoch;

        let mut container = div()
            .h(px(28.0))
            .flex()
            .items_center()
            .gap(px(file_tree_panel_tabs::TAB_GAP));

        for item in TAB_ITEMS {
            let is_active = *current == item.panel;
            let is_prev = *prev == item.panel;
            let panel_clone = item.panel.clone();
            let active_w = item.active_width;
            let label = item.label;

            let btn = file_tree_panel_tabs::build_tab_button(item, is_active, &theme)
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        let old = this.file_tree_panel_tabs.current.clone();
                        if old != panel_clone {
                            this.file_tree_panel_tabs.select(panel_clone.clone());
                            // 切到 Git 标签时确保面板已创建并初始化（订阅文件监视），
                            // 同时懒创建提交输入框（需要 Window）。
                            if panel_clone == FileTreePanel::Git {
                                this.ensure_git_panel(cx);
                                this.ensure_git_commit_editor(window, cx);
                            }
                            // 切到搜索标签：确保面板已创建，并把焦点交给查询框
                            // （点击标签后直接开始输入是这里的预期交互）。
                            if panel_clone == FileTreePanel::Search {
                                this.ensure_file_search_panel(cx);
                                if let Some(panel) = this.file_search_panel.clone() {
                                    panel.update(cx, |panel, cx| panel.request_focus(cx));
                                }
                            }
                            cx.notify();
                            this.notify_app_window(cx);
                        }
                    }),
                )
                .with_animation(
                    (label, anim_epoch),
                    Animation::new(Duration::from_millis(200)).with_easing(ease_in_out),
                    move |this, delta| {
                        let factor_target: f32 = if is_active { 1.0 } else { 0.0 };
                        let factor_source: f32 = if is_prev { 1.0 } else { 0.0 };
                        let width_factor = factor_source + (factor_target - factor_source) * delta;
                        let w = 28.0 + (active_w - 28.0) * width_factor;
                        let text_w = 28.0 * width_factor;
                        let gap_w = 4.0 * width_factor;

                        let this = this.w(px(w)).gap(px(gap_w));

                        if width_factor > 0.0 {
                            this.child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if is_active {
                                        theme.accent_foreground
                                    } else {
                                        theme.text
                                    })
                                    .flex_none()
                                    .w(px(text_w))
                                    .h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .opacity(width_factor)
                                    .overflow_hidden()
                                    .child(label),
                            )
                        } else {
                            this
                        }
                    },
                );

            container = container.child(btn);
        }

        container.into_any_element()
    }
}

#[cfg(test)]
mod absolute_inset_tests {
    use super::SIDEBAR_SCROLLBAR_GAP;
    use gpui::prelude::*;
    use gpui::{Context, IntoElement, ParentElement, Render, Styled, Window, div, px};

    /// 绝对定位的 `right`/`bottom` 相对**边框盒内侧**，父级 `padding` 不参与。
    ///
    /// 这条是文件树滚动条「完全看不见」的根因：侧栏 `inner` 有 `pr(12)`，
    /// 若按「绝对定位在内容区内」补偿（`right: -(12 - gap)`），滚动条会被推到
    /// 盒子外面（实测 300px 宽的盒子里落到 x=304）。把这个事实固定成测试，
    /// 以后就不会再按错误假设去减留白。
    struct Probe;
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .relative()
                .w(px(300.))
                .h(px(300.))
                .pr(px(12.))
                .pb(px(16.))
                .child(
                    div()
                        .id("probe-right0")
                        .debug_selector(|| "probe-right0".to_string())
                        .absolute()
                        .right(px(0.))
                        .bottom(px(0.))
                        .w(px(6.))
                        .h(px(6.)),
                )
        }
    }

    #[gpui::test]
    fn absolute_inset_ignores_parent_padding(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let window = cx.open_window(gpui::size(px(300.), px(300.)), |_, _| Probe);
        let handle: gpui::AnyWindowHandle = window.into();
        let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        let bounds = cx.debug_bounds("probe-right0").expect("探针元素必须渲染");
        // 右缘贴住 300（而不是 300 - 12），证明 `pr(12)` 不参与定位。
        assert_eq!(
            bounds.right(),
            px(300.),
            "绝对定位 right:0 应贴在边框盒内侧，不受父级 padding 影响（实际 right={:?}）",
            bounds.right()
        );
        assert_eq!(
            bounds.bottom(),
            px(300.),
            "bottom:0 同理，不受 pb(16) 影响（实际 bottom={:?}）",
            bounds.bottom()
        );

        // 侧栏的真实层次：窗口 > padded(pb 8) > inner(玻璃面板, pb 16)。
        // 滚动条挂在 `inner` 上，因此它贴的是**面板**底边——距窗口底边还多出
        // 外层那 8px。搞错这一层会把滚动条推到面板外面（贴到窗口边上）。
        let panel_bottom = px(300.) - px(8.); // padded 的 pb(8) 之后
        assert_eq!(
            panel_bottom - px(SIDEBAR_SCROLLBAR_GAP),
            px(290.),
            "横向条应落在面板底边上方 gap 处（面板底边 {panel_bottom:?}）"
        );
    }
}
