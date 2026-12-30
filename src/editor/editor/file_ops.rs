use super::*;

impl Editor {
    pub(super) fn pin_active_preview(&mut self) {
        if self.preview_file_id == self.active_file_id {
            self.preview_file_id = None;
        }
    }

    pub(super) fn finish_preview_open(
        &mut self,
        previous: Option<SharedString>,
        target_id: String,
        current_was_pinned: bool,
        cx: &mut Context<Self>,
    ) {
        // 加载去重或打开失败时 active 可能仍是旧标签；不能误改它的 preview 状态。
        if self.active_file_id.as_deref() != Some(target_id.as_str()) {
            return;
        }
        let current: SharedString = target_id.into();
        if previous.as_ref() != Some(&current)
            && let Some(previous) = previous
            && let Some(index) = self.open_files.iter().position(|file| file.id == previous)
        {
            self.flush_all_live_shadows(cx);
            if !self.file_is_dirty(&self.open_files[index], cx) {
                self.close_file_direct(previous.as_ref(), cx);
            }
        }
        self.preview_file_id = if current_was_pinned {
            None
        } else {
            Some(current)
        };
    }

    pub fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_local_file(path, window, cx);
        self.pin_active_preview();
    }

    pub fn preview_local_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_id = Self::local_tab_id(&path);
        let current_was_pinned = self
            .open_files
            .iter()
            .any(|file| file.id.as_ref() == target_id)
            && self.preview_file_id.as_deref() != Some(target_id.as_str());
        let previous = self.preview_file_id.clone();
        self.open_local_file(path, window, cx);
        self.finish_preview_open(previous, target_id, current_was_pinned, cx);
    }

    /// Terminal `Cmd+Click`: open local file and jump to `line:col`.
    pub fn open_file_at_line_col(
        &mut self,
        path: PathBuf,
        line: Option<u32>,
        col: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_local_file_at(path, window, cx, line, col);
    }

    /// Terminal `Cmd+Click`: open remote file and jump to `line:col`.
    pub fn open_remote_file_at_line_col(
        &mut self,
        path: String,
        ssh_config: SshConnectionConfig,
        line: Option<u32>,
        col: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_file_at(path, ssh_config, window, cx, line, col);
    }

    /// Apply a `line:col` jump to an already-open tab. No-op when `line` is
    /// `None` or the tab is still loading (caller should use `pending_jumps`).
    ///
    /// 跳转的落点包含**键盘焦点**：见 [`Self::focus_editor_tab`]。
    pub fn jump_to_line_col(
        &mut self,
        tab_id: &str,
        line: u32,
        col: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::components::input::RopeExt;
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // 图片/二进制预览没有文本行概念：只切换、不跳转。
        if crate::editor::image_viewer::is_image_file(Path::new(&file.path)) {
            self.switch_to_file(tab_id, cx);
            return;
        }
        if file.is_loading {
            self.pending_jumps.insert(tab_id.to_string(), (line, col));
            self.switch_to_file(tab_id, cx);
            return;
        }
        // Markdown live tabs keep the real text in LiveMarkdownView, not the
        // shadow InputState: jump the live model and give it keyboard focus.
        if let Some(live) = file.live().cloned() {
            live.update(cx, |view, cx| {
                view.jump_to_line_col(line, col, cx);
            });
            self.switch_to_file(tab_id, cx);
            window.focus(&live.read(cx).focus_handle(), cx);
            return;
        }
        let editor_state = file.editor_state.clone();
        editor_state.update(cx, |state, cx| {
            let total = state.text().lines_len().max(1);
            let line = (line as usize).clamp(1, total);
            let col = col.unwrap_or(1).max(1) as usize;
            let row = line - 1;
            let line_start = state.text().line_start_offset(row);
            let line_end = state.text().line_content_end_offset(row);
            let mut offset = line_start;
            let mut remaining = col - 1;
            for ch in state.text().slice(line_start..line_end).chars() {
                if remaining == 0 {
                    break;
                }
                remaining -= 1;
                offset += ch.len_utf8();
            }
            state.selected_range = (offset..offset).into();
            state.scroll_to_center(offset, cx);
            cx.notify();
        });
        self.switch_to_file(tab_id, cx);
        self.focus_editor_tab(tab_id, window, cx);
    }

    /// LSP 位置跳转：按 UTF-16 列精确换算字节 offset。
    ///
    /// 不能复用 [`Self::jump_to_line_col`]：那条路径给终端 Cmd+Click 用，
    /// 列按 Unicode `char` 计数；LSP 的 `character` 是 UTF-16 code unit。
    /// 目标行在落点之前有 emoji（非 BMP）时，两者会差出若干列。
    pub(super) fn jump_to_lsp_position(
        &mut self,
        tab_id: &str,
        position: lsp_types::Position,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // 图片/二进制预览没有文本行概念：只切换、不跳转。
        if crate::editor::image_viewer::is_image_file(Path::new(&file.path)) {
            self.switch_to_file(tab_id, cx);
            return;
        }
        if file.is_loading {
            // 内容还没到，拿不到 rope；保留原始 LSP Position，加载完成后换算。
            self.pending_lsp_jumps.insert(tab_id.to_string(), position);
            self.switch_to_file(tab_id, cx);
            return;
        }
        let editor_state = file.editor_state.clone();
        editor_state.update(cx, |state, cx| {
            let offset = crate::editor::lsp::features::position_to_offset(state.text(), position);
            let offset = offset.min(state.text().len());
            state.selected_range = (offset..offset).into();
            state.scroll_to_center(offset, cx);
            cx.notify();
        });
        self.switch_to_file(tab_id, cx);
        self.focus_editor_tab(tab_id, window, cx);
    }

    /// 按路径与后端（本地/远端主机）找一个已打开的标签。
    ///
    /// LSP 跳转打开目标文件后，标签 id 由打开路径与远端归属共同决定；直接
    /// 用 path 猜 id 会在远端或已打开标签上失效。这里按实际字段匹配。
    pub(super) fn find_open_tab_by_path(
        &self,
        path: &str,
        ssh: Option<&SshConnectionConfig>,
    ) -> Option<String> {
        self.open_files
            .iter()
            .find(|f| {
                f.log().is_none()
                    && f.problems().is_none()
                    && f.path == path
                    && match (&f.ssh_config, ssh) {
                        (None, None) => true,
                        (Some(a), Some(b)) => {
                            a.host == b.host && a.port == b.port && a.username == b.username
                        }
                        _ => false,
                    }
            })
            .map(|f| f.id.to_string())
    }

    /// 把键盘焦点交给这个标签的编辑器。
    ///
    /// 只设 `selected_range` 不够：**选区与光标的绘制都以 focus 为门**
    /// （`components/input/element.rs` 的 `layout_selections` 与
    /// `should_paint_cursor` 在非聚焦时直接返回），所以用户看到的是
    /// 「文件打开了，光标却没跳过去，接着敲键还打在原来那个文件里」。
    /// 对照 VSCode：`openCodeEditor` 不带 `preserveFocus`，目标编辑器所在
    /// 分组被激活（`editorGroupView.ts` 的 `activateGroup`）。
    pub(super) fn focus_editor_tab(&mut self, tab_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // 这几种标签渲染的不是 InputState（diff / 图片 / 实时 md / 日志各有
        // 自己的视图），聚焦一个屏幕上不存在的输入框等于把键盘焦点从界面上
        // 拿走。
        if file.diff().is_some()
            || file.image().is_some()
            || file.log().is_some()
            || file.problems().is_some()
        {
            return;
        }
        if let Some(live) = file.live().cloned() {
            window.focus(&live.read(cx).focus_handle(), cx);
            return;
        }
        let focus_handle = file.editor_state.read(cx).focus_handle.clone();
        window.focus(&focus_handle, cx);
    }

    pub(super) fn take_pending_jump(&mut self, tab_id: &str) -> Option<(u32, Option<u32>)> {
        self.pending_jumps.remove(tab_id)
    }

    /// Apply a pending markdown heading-anchor jump after an async load.
    pub(super) fn apply_pending_live_anchor(
        &mut self,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(slug) = self.pending_anchors.remove(tab_id) else {
            return;
        };
        let live = self
            .open_files
            .iter()
            .find(|f| f.id.as_ref() == tab_id)
            .and_then(|f| f.live().cloned());
        let Some(live) = live else {
            return;
        };
        live.update(cx, |view, cx| {
            let _ = view.jump_to_anchor(&slug, cx);
        });
        self.switch_to_file(tab_id, cx);
        window.focus(&live.read(cx).focus_handle(), cx);
    }

    /// Jump to a heading anchor in an open live-markdown tab (deferring until
    /// an async load finishes).
    pub(super) fn jump_live_tab_to_anchor(
        &mut self,
        tab_id: &str,
        slug: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        if file.is_loading {
            self.pending_anchors
                .insert(tab_id.to_string(), slug.to_string());
            self.switch_to_file(tab_id, cx);
            return;
        }
        let Some(live) = file.live().cloned() else {
            return;
        };
        live.update(cx, |view, cx| {
            let _ = view.jump_to_anchor(slug, cx);
        });
        self.switch_to_file(tab_id, cx);
        window.focus(&live.read(cx).focus_handle(), cx);
    }

    /// diff 标签 id：仓库标识 + 相对路径。
    /// 本地仓库用 root，远程用 SSH 目标（同一路径在两台服务器上是不同仓库）。
    /// 两种形态都以 `/{rel_path}` 结尾，`refresh_diff_for_path` 的后缀匹配
    /// 依赖这一性质。
    pub(super) fn diff_tab_id(rel_path: &str, repo: &crate::editor::git_repository::GitRepository) -> String {
        match repo.ssh_config() {
            Some(config) => {
                format!(
                    "diff-{}@{}:{}/{}",
                    config.username, config.host, config.port, rel_path
                )
            }
            None => format!("diff-{}/{}", repo.root(), rel_path),
        }
    }

    /// 比较文件树中任意两个文件（本地或同一 SSH 后端）。
    pub fn open_file_comparison(
        &mut self,
        left: PathBuf,
        right: PathBuf,
        ssh_config: Option<SshConnectionConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let left_for_read = left.clone();
        let right_for_read = right.clone();
        let config_for_read = ssh_config.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    Ok::<_, String>((
                        load_comparison_text(&left_for_read, config_for_read.as_ref())?,
                        load_comparison_text(&right_for_read, config_for_read.as_ref())?,
                    ))
                })
                .await;
            this.update_in(cx, |editor, window, cx| match result {
                Ok((left_text, right_text)) => {
                    let repo = crate::editor::git_repository::GitRepository::for_comparison(
                        &left,
                        ssh_config.clone(),
                    );
                    let tab_id = format!(
                        "compare-{}:{} ↔ {}",
                        ssh_config
                            .as_ref()
                            .map(|config| config.host_label())
                            .unwrap_or_else(|| "local".to_string()),
                        left.display(),
                        right.display()
                    );
                    if editor.open_files.iter().any(|file| file.id == tab_id) {
                        // 只读比较无需保留旧视图；重建才能使用本次读到的新文本。
                        editor.close_file_direct(&tab_id, cx);
                    }
                    let left_label = left
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| left.display().to_string());
                    let right_label = right
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| right.display().to_string());
                    let label = format!("{left_label} ↔ {right_label}");
                    let path = label.clone();
                    let editor_state = cx.new(|cx| {
                        let mut state = InputState::new(window, cx).multi_line(true);
                        state.disabled = true;
                        state
                    });
                    let editor_weak = cx.entity().downgrade();
                    let diff_view = cx.new(|cx| {
                        crate::editor::diff::DiffView::new_comparison(
                            crate::editor::diff::FileComparison {
                                left_path: left.to_string_lossy().into_owned(),
                                right_path: right.to_string_lossy().into_owned(),
                                left_text,
                                right_text,
                            },
                            repo.clone(),
                            editor_weak,
                            window,
                            cx,
                        )
                    });
                    editor.push_diff_tab(tab_id, path, label, editor_state, diff_view, repo, cx);
                }
                Err(error) => editor.show_notification(
                    format!("无法比较文件: {error}"),
                    NotificationKind::Error,
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// Opens the diff tab instantly; content loads in the background.
    /// 同一文件只有一个 diff tab（VSCode 行为）：已存在则切换并按需切换
    /// 工作区/已暂存内容；`staged` 为 true 打开已暂存 diff（HEAD↔暂存区）。
    /// 打开历史提交中单个文件的只读 Diff 预览（对比 `<hash>^:<path>` 与 `<hash>:<path>`）。
    pub fn open_commit_file_diff(
        &mut self,
        hash: String,
        short_hash: String,
        path: String,
        repo: GitRepository,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = match repo.ssh_config() {
            Some(config) => format!(
                "commit-diff-{}@{}:{}-{}-{}",
                config.username, config.host, config.port, hash, path
            ),
            None => format!("commit-diff-{}-{}-{}", repo.root(), hash, path),
        };
        if let Some(file) = self.open_files.iter().find(|file| file.id == tab_id) {
            let id = file.id.clone();
            self.switch_to_file(&id, cx);
            return;
        }

        let repo_for_fetch = repo.clone();
        let hash_for_fetch = hash.clone();
        let path_for_fetch = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    repo_for_fetch.commit_file_contents(&hash_for_fetch, &path_for_fetch)
                })
                .await;
            this.update_in(cx, |editor, window, cx| match result {
                Ok((left_text, right_text)) => {
                    if editor.open_files.iter().any(|file| file.id == tab_id) {
                        editor.switch_to_file(&tab_id, cx);
                        return;
                    }
                    let file_name = path
                        .rsplit('/')
                        .next()
                        .filter(|n| !n.is_empty())
                        .unwrap_or(&path);
                    let label = format!("{file_name} ({short_hash})");
                    let editor_state = cx.new(|cx| {
                        let mut state = InputState::new(window, cx).multi_line(true);
                        state.disabled = true;
                        state
                    });
                    let editor_weak = cx.entity().downgrade();
                    let diff_view = cx.new(|cx| {
                        crate::editor::diff::DiffView::new_comparison(
                            crate::editor::diff::FileComparison {
                                left_path: format!("{short_hash}^:{path}"),
                                right_path: format!("{short_hash}:{path}"),
                                left_text,
                                right_text,
                            },
                            repo.clone(),
                            editor_weak,
                            window,
                            cx,
                        )
                    });
                    editor.push_diff_tab(
                        tab_id,
                        path,
                        label,
                        editor_state,
                        diff_view,
                        repo,
                        cx,
                    );
                }
                Err(error) => editor.show_notification(
                    format!("无法加载提交差异：{error}"),
                    NotificationKind::Error,
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// 打开（或切到）「全部未提交更改」的合并审阅标签。
    pub fn open_all_changes_diff(
        &mut self,
        repo: GitRepository,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = match repo.ssh_config() {
            Some(config) => format!(
                "diff-all-{}@{}:{}/all",
                config.username, config.host, config.port
            ),
            None => format!("diff-all-{}/all", repo.root()),
        };
        if let Some(file) = self.open_files.iter().find(|file| file.id == tab_id) {
            let id = file.id.clone();
            self.switch_to_file(&id, cx);
            return;
        }
        let editor_state = cx.new(|cx| {
            let mut state = InputState::new(window, cx).multi_line(true);
            state.disabled = true;
            state
        });
        let editor_weak = cx.entity().downgrade();
        let full_label = "全部未提交更改".to_string();
        let diff_view = cx.new(|cx| {
            crate::editor::diff::DiffView::new_all_changes(repo.clone(), editor_weak, window, cx)
        });
        let diff_repo = repo.clone();
        self.push_diff_tab(
            tab_id,
            full_label.clone(),
            full_label,
            editor_state,
            diff_view,
            diff_repo,
            cx,
        );
    }

    pub fn open_diff_file_loading(
        &mut self,
        path: String,
        repo: crate::editor::git_repository::GitRepository,
        staged: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // tab id 必须含仓库标识：此前只有 `diff-{relpath}`，同一编辑器里
        // 打开两个仓库的同名相对路径（本地 A + 远程 B 的 src/main.rs）时
        // 会命中旧 tab，显示另一个仓库的内容。
        let tab_id = Self::diff_tab_id(&path, &repo);
        if let Some(file) = self.open_files.iter().find(|file| file.id == tab_id) {
            if let Some(view) = file.diff().cloned() {
                view.update(cx, |v, cx| v.set_kind(staged, cx));
            }
            self.switch_to_file(&tab_id, cx);
            return;
        }

        // VSCode 风格：tab 只显示文件名。
        let label = match path.rsplit('/').next() {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => path.clone(),
        };
        let editor_state = cx.new(|cx| {
            let mut state = InputState::new(window, cx).multi_line(true);
            state.disabled = true;
            state
        });
        let editor_weak = cx.entity().downgrade();
        let diff_repo = repo.clone();
        let diff_view = cx.new(|cx| {
            crate::editor::diff::DiffView::new_loading(
                path.clone(),
                repo,
                staged,
                editor_weak,
                window,
                cx,
            )
        });
        self.push_diff_tab(tab_id, path, label, editor_state, diff_view, diff_repo, cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_diff_tab(
        &mut self,
        tab_id: String,
        path: String,
        label: String,
        editor_state: Entity<InputState>,
        diff_view: Entity<crate::editor::diff::DiffView>,
        diff_repo: crate::editor::git_repository::GitRepository,
        cx: &mut Context<Self>,
    ) {
        if self.open_files.is_empty() {
            self.begin_open_animation();
        }
        self.open_files.push(EditorFile {
            id: tab_id.clone().into(),
            path: path.clone(),
            label,
            ssh_config: None,
            editor_state,
            original_content: String::new(),
            encoding: FileEncoding::Utf8,
            read_only: false,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading: false,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: false,
            content: TabContent::Diff {
                view: diff_view,
                repo: Some(diff_repo),
            },
            lsp: None,
        });

        self.tab_bar.update(cx, |tab_bar, cx| {
            let tab_label = self
                .open_files
                .iter()
                .find(|f| f.id.as_ref() == tab_id)
                .map(|f| f.label.to_string())
                .unwrap_or_else(|| tab_id.clone());
            tab_bar.add_tab(
                TabItem::new(&tab_id, tab_label).with_icon(Some(Icon::Git)),
                cx,
            );
        });

        self.switch_to_file(&tab_id, cx);
        cx.notify();
    }

    /// 复用切组前缓存的 DiffView 实体：保留未保存编辑/滚动/折叠，后台内容无需重载。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_existing_diff_tab(
        &mut self,
        tab_id: String,
        path: String,
        label: String,
        diff_view: Entity<crate::editor::diff::DiffView>,
        diff_repo: Option<crate::editor::git_repository::GitRepository>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_files.iter().any(|file| file.id == tab_id) {
            self.switch_to_file(&tab_id, cx);
            return;
        }
        if self.open_files.is_empty() {
            self.begin_open_animation();
        }
        let editor_state = cx.new(|cx| {
            let mut state = InputState::new(window, cx).multi_line(true);
            state.disabled = true;
            state
        });
        self.open_files.push(EditorFile {
            id: tab_id.clone().into(),
            path: path.clone(),
            label,
            ssh_config: None,
            editor_state,
            original_content: String::new(),
            encoding: FileEncoding::Utf8,
            read_only: false,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading: false,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: false,
            content: TabContent::Diff {
                view: diff_view,
                repo: diff_repo,
            },
            lsp: None,
        });
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.add_tab(
                TabItem::new(&tab_id, format!("Diff: {}", path)).with_icon(Some(Icon::Git)),
                cx,
            );
        });
        self.switch_to_file(&tab_id, cx);
        cx.notify();
    }

    pub(super) fn open_local_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_local_file_inner(path, window, cx, OpenOptions { silent: false });
    }

    pub(super) fn local_tab_id(path: &Path) -> String {
        let path_str = path.to_string_lossy();
        if Self::default_live_mode(path) {
            format!("editor-{path_str}{}", Self::MARKDOWN_LIVE_SUFFIX)
        } else {
            format!("editor-{path_str}")
        }
    }

    pub(super) fn open_local_file_at(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        line: Option<u32>,
        col: Option<u32>,
    ) {
        let tab_id = Self::local_tab_id(&path);
        // Already open (or loading): switch + jump (or defer via pending).
        if self.open_files.iter().any(|f| f.id == tab_id) {
            self.switch_to_file(&tab_id, cx);
            if let Some(line) = line {
                self.jump_to_line_col(&tab_id, line, col, window, cx);
            }
            return;
        }
        if self.loading_gens.contains_key(&tab_id) {
            if let Some(line) = line {
                self.pending_jumps.insert(tab_id, (line, col));
            }
            return;
        }
        // 图片走 ImageViewer，没有行列概念：不记录 pending，避免泄漏后误跳。
        if line.is_some() && crate::editor::image_viewer::is_image_file(&path) {
            self.open_local_file_inner(path, window, cx, OpenOptions { silent: false });
            return;
        }
        if let Some(line) = line {
            self.pending_jumps.insert(tab_id.clone(), (line, col));
        }
        self.open_local_file_inner(path, window, cx, OpenOptions { silent: false });
    }

    /// `silent` 透传给 [`Self::spawn_file_load`]：恢复会话时为 true，
    /// 加载失败只关标签、不弹模态框（见 [`Self::spawn_file_load`] 的文档）。
    pub(super) fn open_local_file_inner(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        options: OpenOptions,
    ) {
        let live_mode = Self::default_live_mode(&path);
        let silent = options.silent;
        let path_str = path.to_string_lossy().to_string();
        let tab_id = Self::local_tab_id(&path);
        let is_image = crate::editor::image_viewer::is_image_file(&path);
        log::debug!("open_local_file: path={:?}, is_image={}", path, is_image);

        if self.open_files.iter().any(|f| f.id == tab_id) {
            self.switch_to_file(&tab_id, cx);
            return;
        }

        if self.loading_gens.contains_key(&tab_id) {
            return;
        }

        if is_image {
            self.open_image_file(tab_id, path_str, path, None, window, cx);
            return;
        }

        let load_gen = self.begin_load(&tab_id);
        let path_for_task = path.clone();

        self.open_file_with_content(
            OpenFileRequest {
                tab_id: tab_id.clone(),
                path_str,
                content: String::new(),
                path,
                ssh_config: None,
                encoding: FileEncoding::Utf8,
                read_only: false,
                is_loading: true,
                live_mode,
            },
            window,
            cx,
        );

        self.spawn_file_load(
            tab_id,
            load_gen,
            Arc::new(move || load_local_text(&path_for_task)),
            "读取文件失败",
            "无法读取本地文件",
            silent,
            window,
            cx,
        );
    }

    /// `silent` 控制加载失败时要不要弹窗。
    ///
    /// # 为什么恢复会话必须静默
    ///
    /// 恢复标签页组/文件树时会**重新加载**每个打开的文件，而文件可能在组被
    /// 挂起期间被删掉、被移走，或者远端主机连不上。那些是正常情况，不是用户
    /// 当下发起的操作——对着一个后台恢复动作弹「无法读取文件：No such file or
    /// directory (os error 2)」的模态框，用户既没做错什么，也不知道该点哪个
    /// 按钮（「重新加载」只会再失败一次）。直接关掉这个标签即可。
    ///
    /// 用户**主动**打开文件失败时仍然要弹：那时错误是操作的结果，需要可见。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_file_load(
        &mut self,
        tab_id: String,
        load_generation: u64,
        load_content: Arc<dyn Fn() -> Result<LoadedText, String> + Send + Sync>,
        error_title: &'static str,
        error_prefix: &'static str,
        silent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_handle = window.window_handle();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                let still_current = weak
                    .update(cx, |this, _cx| {
                        this.is_load_current(&tab_id, load_generation)
                            && this.open_files.iter().any(|f| f.id == tab_id)
                    })
                    .unwrap_or(false);
                if !still_current {
                    let _ = weak.update(cx, |this, _cx| {
                        if this.is_load_current(&tab_id, load_generation) {
                            this.loading_gens.remove(&tab_id);
                        }
                    });
                    break;
                }

                let load_content = load_content.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { load_content() })
                    .await;
                log::info!(
                    "remote-open: load future completed tab={} ok={}",
                    tab_id,
                    result.is_ok()
                );

                match result {
                    Ok(loaded) => {
                        // `update_in`：这一段的结尾要把跳转落点连**焦点**一起
                        // 应用（`take_pending_jump` → `jump_to_line_col`），而
                        // 聚焦需要 window。
                        let _ = weak.update_in(cx, |this, window, cx| {
                            if !this.is_load_current(&tab_id, load_generation) {
                                return;
                            }
                            this.loading_gens.remove(&tab_id);
                            #[allow(unused_mut)]
                            let mut recovered_draft = false;
                            let large_file_note = loaded.large_file_note.clone();
                            if let Some(file) = this.open_files.iter_mut().find(|f| f.id == tab_id)
                            {
                                file.original_content = loaded.text.clone();
                                file.encoding = loaded.encoding;
                                file.read_only = loaded.read_only;
                                file.remote_stamp = loaded.remote_stamp.clone();
                                file.is_loading = false;
                                // 异步加载完成后应用 .editorconfig / 缩进自动探测
                                let local_path = if file.ssh_config.is_none() {
                                    Some(std::path::Path::new(&file.path))
                                } else {
                                    None
                                };
                                let resolved_indent = crate::editor::indent_detect::resolve_indent_config(
                                    local_path,
                                    &loaded.text,
                                    crate::components::input::TabSize::default(),
                                );

                                // 崩溃恢复：若存在与磁盘基线不同的未保存备份快照，自动还原到编辑器并标脏。
                                #[allow(unused_mut)]
                                let mut initial_text = loaded.text.clone();
                                #[cfg(not(test))]
                                if !loaded.read_only
                                    && file.ssh_config.is_none()
                                    && let Some(backup) = crate::editor::backup::BackupStore::default_store()
                                        .load_backup(&file.path)
                                {
                                    if backup.content != loaded.text {
                                        initial_text = backup.content;
                                        recovered_draft = true;
                                    } else {
                                        crate::editor::backup::BackupStore::default_store()
                                            .remove_backup(&file.path);
                                    }
                                }

                                file.dirty = recovered_draft;
                                // 只读文件：置为禁用，避免编辑后保存才报错。
                                file.editor_state.update(cx, |state, cx| {
                                    state.tab_size = resolved_indent.tab_size;
                                    state.disabled = loaded.read_only;
                                    state.set_text(initial_text.clone(), cx);
                                });
                                if let Some(live) = file.live() {
                                    let live_read_only = loaded.read_only;
                                    live.update(cx, |view, cx| {
                                        view.set_text(&initial_text, cx);
                                        view.set_read_only(live_read_only, cx);
                                    });
                                }
                                // 缓存远程文件内容到 RemoteFileTreeCache
                                if let Some(ref ssh_config) = file.ssh_config {
                                    crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                                        .lock()
                                        .insert_file_content(
                                            ssh_config,
                                            std::path::Path::new(&file.path),
                                            loaded.text.clone(),
                                            loaded.encoding,
                                            true,
                                        );
                                }
                                // 后台计算 Git 行变更标记（行号区色条）
                                this.refresh_git_marks(&tab_id, cx);
                            }
                            if recovered_draft {
                                this.sync_tab_modified(&tab_id, true, cx);
                                this.show_notification(
                                    "已从崩溃恢复快照还原未保存修改（保存生效，:e! 放弃）",
                                    NotificationKind::Info,
                                    cx,
                                );
                            } else if let Some(note) = large_file_note {
                                this.show_notification(note, NotificationKind::Info, cx);
                            }
                            // LSP deferred jump: the target text is available
                            // now, so the UTF-16 LSP position can be converted
                            // to an exact byte offset.
                            if let Some(position) = this.pending_lsp_jumps.remove(&tab_id) {
                                this.jump_to_lsp_position(&tab_id, position, window, cx);
                            } else if let Some((line, col)) = this.take_pending_jump(&tab_id) {
                                // Terminal Cmd+Click deferred jump: content just
                                // arrived, apply line:col now (clamped to total).
                                this.jump_to_line_col(&tab_id, line, col, window, cx);
                            } else if this.pending_anchors.contains_key(&tab_id) {
                                this.apply_pending_live_anchor(&tab_id, window, cx);
                            }
                            // 加载完成才有内容：此时才接语言服务器（didOpen
                            // 需要把全文发给服务器）。远端同样要接——服务器
                            // 跑在那台主机上，`start_lsp_for_tab` 自己按标签
                            // 的 ssh_config 分流；漏掉这条的话远程文件永远
                            // 只在「同步加载完成」的那一次机会之外没有诊断。
                            this.start_lsp_for_tab(&tab_id, cx);
                            let file_path = this
                                .open_files
                                .iter()
                                .find(|f| f.id == tab_id)
                                .map(|f| f.path.clone());
                            if let Some(file_path) = file_path {
                                this.tab_bar.update(cx, |tab_bar, cx| {
                                    tab_bar.modify_tab(
                                        &tab_id,
                                        |tab| {
                                            tab.icon = Some(file_icon_or_default(Path::new(
                                                &file_path,
                                            )));
                                            tab.is_loading = false;
                                        },
                                        cx,
                                    );
                                });
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(msg) => {
                        let still_current = weak
                            .update(cx, |this, _cx| {
                                this.is_load_current(&tab_id, load_generation)
                                    && this.open_files.iter().any(|f| f.id == tab_id)
                            })
                            .unwrap_or(false);
                        if !still_current {
                            break;
                        }

                        // 静默（会话/标签页组恢复）：文件可能在挂起期间被删掉或
                        // 远端不可达。直接关掉标签，不弹模态框——见
                        // `spawn_file_load` 的文档。
                        if silent {
                            let _ = weak.update(cx, |this, cx| {
                                if this.is_load_current(&tab_id, load_generation) {
                                    this.loading_gens.remove(&tab_id);
                                    this.close_file_direct(&tab_id, cx);
                                }
                                cx.notify();
                            });
                            break;
                        }

                        let close = match cx.update_window(window_handle, |_view, window, cx| {
                            window.prompt(
                                gpui::PromptLevel::Warning,
                                error_title,
                                Some(&format!("{}:\n{}\n\n重试或关闭标签页?", error_prefix, msg)),
                                &["重新加载", "关闭标签页"],
                                cx,
                            )
                        }) {
                            Ok(promise) => promise.await.unwrap_or(1) != 0,
                            Err(_) => true,
                        };
                        if close {
                            let _ = weak.update(cx, |this, cx| {
                                if this.is_load_current(&tab_id, load_generation) {
                                    this.loading_gens.remove(&tab_id);
                                    this.close_file_direct(&tab_id, cx);
                                }
                                cx.notify();
                            });
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    /// 远程标签的 id：**必须带主机**。
    ///
    /// 只用路径会在两台主机之间撞车——同一份 checkout 在两台机器上路径完全
    /// 相同，于是第二台的主机打开 `a.rs` 会命中第一台已开的 tab：`switch_to_file`
    /// 把用户切到**另一台机器**的内容上，看起来在编辑远端文件，实际保存会写回
    /// 错的那台。带上 `user@host:port` 后，不同主机天然是不同标签
    /// （与 `ServerKey` 按主机分开的口径一致）。
    pub(super) fn remote_tab_id(path: &str, ssh_config: &SshConnectionConfig, suffix: &str) -> String {
        format!(
            "editor-remote-{}-{path}{suffix}",
            ssh_config.connection_string()
        )
    }

    pub fn open_remote_file(
        &mut self,
        path: String,
        ssh_config: SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_file_inner(path, ssh_config, window, cx, OpenOptions { silent: false });
        self.pin_active_preview();
    }

    pub fn preview_remote_file(
        &mut self,
        path: String,
        ssh_config: SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::info!("remote-open: preview start {path}");
        let suffix = if Self::default_live_mode(Path::new(&path)) {
            Self::MARKDOWN_LIVE_SUFFIX
        } else {
            ""
        };
        let target_id = Self::remote_tab_id(&path, &ssh_config, suffix);
        let current_was_pinned = self
            .open_files
            .iter()
            .any(|file| file.id.as_ref() == target_id)
            && self.preview_file_id.as_deref() != Some(target_id.as_str());
        let previous = self.preview_file_id.clone();
        self.open_remote_file_inner(
            path.clone(),
            ssh_config,
            window,
            cx,
            OpenOptions { silent: false },
        );
        self.finish_preview_open(previous, target_id, current_was_pinned, cx);
        log::info!("remote-open: preview returned {path}");
    }

    pub(super) fn open_remote_file_at(
        &mut self,
        path: String,
        ssh_config: SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
        line: Option<u32>,
        col: Option<u32>,
    ) {
        let live_mode = Self::default_live_mode(std::path::Path::new(&path));
        let tab_id = Self::remote_tab_id(
            &path,
            &ssh_config,
            if live_mode {
                Self::MARKDOWN_LIVE_SUFFIX
            } else {
                ""
            },
        );
        if self.open_files.iter().any(|f| f.id == tab_id) {
            self.switch_to_file(&tab_id, cx);
            if let Some(line) = line {
                self.jump_to_line_col(&tab_id, line, col, window, cx);
            }
            return;
        }
        if self.loading_gens.contains_key(&tab_id) {
            if let Some(line) = line {
                self.pending_jumps.insert(tab_id, (line, col));
            }
            return;
        }
        // 图片走 ImageViewer，没有行列概念：不记录 pending，避免泄漏后误跳。
        if line.is_some() && crate::editor::image_viewer::is_image_file(std::path::Path::new(&path))
        {
            self.open_remote_file_inner(
                path,
                ssh_config,
                window,
                cx,
                OpenOptions { silent: false },
            );
            return;
        }
        if let Some(line) = line {
            self.pending_jumps.insert(tab_id.clone(), (line, col));
        }
        self.open_remote_file_inner(path, ssh_config, window, cx, OpenOptions { silent: false });
        // Cached remote files open synchronously (`is_loading=false`):
        // apply the pending jump immediately instead of waiting for a load.
        if let Some((line, col)) = self.take_pending_jump(&tab_id) {
            let still_loading = self
                .open_files
                .iter()
                .find(|f| f.id.as_ref() == tab_id.as_str())
                .is_some_and(|f| f.is_loading);
            if still_loading {
                self.pending_jumps.insert(tab_id.clone(), (line, col));
            } else {
                self.jump_to_line_col(&tab_id, line, col, window, cx);
            }
        }
    }

    /// `silent` 透传给 [`Self::spawn_file_load`]：恢复会话时为 true，
    /// 加载失败只关标签、不弹模态框（见 [`Self::spawn_file_load`] 的文档）。
    pub(super) fn open_remote_file_inner(
        &mut self,
        path: String,
        ssh_config: SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
        options: OpenOptions,
    ) {
        let live_mode = Self::default_live_mode(std::path::Path::new(&path));
        let silent = options.silent;
        let suffix = if live_mode {
            Self::MARKDOWN_LIVE_SUFFIX
        } else {
            ""
        };
        let tab_id = Self::remote_tab_id(&path, &ssh_config, suffix);

        if self.open_files.iter().any(|f| f.id == tab_id) {
            self.switch_to_file(&tab_id, cx);
            return;
        }

        if self.loading_gens.contains_key(&tab_id) {
            return;
        }

        if crate::editor::image_viewer::is_image_file(Path::new(&path)) {
            self.open_image_file(
                tab_id,
                path.clone(),
                PathBuf::from(&path),
                Some(ssh_config),
                window,
                cx,
            );
            return;
        }

        // 检查是否有缓存的文件内容（P1: 带 TTL 的 stale-while-revalidate）
        let (cached_content, is_fresh) = {
            let cache = crate::file_manager::file_tree_cache::RemoteFileTreeCache::global().lock();
            let c = cache.get_file_content(&ssh_config, std::path::Path::new(&path));
            let f = cache.is_file_fresh(&ssh_config, std::path::Path::new(&path));
            (c, f)
        };

        if let Some((content, encoding)) = cached_content {
            // 有缓存，直接使用缓存内容秒开
            let tab_id_for_bg = tab_id.clone();
            self.open_file_with_content(
                OpenFileRequest {
                    tab_id: tab_id.clone(),
                    path_str: path.clone(),
                    content,
                    path: PathBuf::from(&path),
                    ssh_config: Some(ssh_config.clone()),
                    encoding,
                    read_only: false,
                    is_loading: false, // 有缓存内容
                    live_mode,
                },
                window,
                cx,
            );
            if !is_fresh {
                let ssh_config = ssh_config.clone();
                let path = path.clone();
                let tab_id = tab_id_for_bg;
                let weak = cx.entity().downgrade();
                cx.spawn(async move |_, cx| {
                    let fetched = cx
                        .background_executor()
                        .spawn({
                            let ssh_config = ssh_config.clone();
                            let path = path.clone();
                            async move {
                                let bytes =
                                    crate::ssh::sftp_fs::read_file_bytes(&ssh_config, &path)
                                        .ok()
                                        .flatten()?;
                                if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
                                    return None;
                                }
                                let decoded = crate::editor::encoding::decode_bytes(&bytes);
                                let stamp = crate::ssh::sftp_fs::metadata(&ssh_config, &path)
                                    .ok()
                                    .map(|meta| crate::ssh::sftp_fs::RemoteFileStamp::from(&meta));
                                Some((decoded.text, decoded.encoding, stamp))
                            }
                        })
                        .await;
                    let Some((fresh_text, fresh_enc, fresh_stamp)) = fetched else {
                        return;
                    };
                    let _ = weak.update(cx, |this, cx| {
                        // 与 `apply_external_reload` 同理：`file.dirty` 与影子
                        // `InputState` 都是防抖滞后的，不先对齐就会把「刚打过字」
                        // 误判成「无本地修改」，随后用磁盘内容覆盖 live 视图。
                        this.flush_all_live_shadows(cx);
                        let Some(file) =
                            this.open_files.iter_mut().find(|f| f.id.as_str() == tab_id)
                        else {
                            return;
                        };
                        let should_update = !file.is_loading
                            && !file.dirty
                            && file.original_content != fresh_text
                            // 影子文本与基线同口径比较（live 标签剥 `\r`），
                            // 否则 CRLF 的 md 永远命中不了这条「陈旧缓存刷新」。
                            && content_matches_baseline(
                                &file.editor_state.read(cx).value(),
                                &file.original_content,
                                file.live().is_some(),
                            );
                        if should_update {
                            file.original_content = fresh_text.clone();
                            file.encoding = fresh_enc;
                            file.remote_stamp = fresh_stamp;
                            file.editor_state
                                .update(cx, |st, cx| st.set_text(fresh_text.clone(), cx));
                            if let Some(live) = file.live() {
                                live.update(cx, |v, cx| v.set_text(&fresh_text, cx));
                            }
                            cx.notify();
                        }
                        crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                            .lock()
                            .insert_file_content(
                                &ssh_config,
                                Path::new(&path),
                                fresh_text,
                                fresh_enc,
                                true,
                            );
                    });
                })
                .detach();
            }
            return;
        }

        // 没有缓存，正常异步加载
        let load_gen = self.begin_load(&tab_id);
        let ssh_config_for_task = ssh_config.clone();
        let path_for_task = path.clone();
        let path_for_log = path.clone();

        self.open_file_with_content(
            OpenFileRequest {
                tab_id: tab_id.clone(),
                path_str: path.clone(),
                content: String::new(),
                path: PathBuf::from(&path),
                ssh_config: Some(ssh_config),
                encoding: FileEncoding::Utf8,
                read_only: false,
                is_loading: true,
                live_mode,
            },
            window,
            cx,
        );

        self.spawn_file_load(
            tab_id,
            load_gen,
            Arc::new(move || {
                // 必须读完整文件并检测编码：GBK 等非 UTF-8 内容
                // 也要能正确打开，二进制则报错拦截（旧实现把二进制当空文件打开，
                // 保存时会静默清空原文件）。
                match load_remote_text(&ssh_config_for_task, &path_for_task) {
                    Ok(loaded) => Ok(loaded),
                    Err(e) => {
                        log::warn!("读取远程文件失败 {}: {}", path_for_log, e);
                        Err(e)
                    }
                }
            }),
            "读取文件失败",
            "无法读取远程文件",
            silent,
            window,
            cx,
        );
    }

    pub(super) fn open_image_file(
        &mut self,
        tab_id: String,
        path_str: String,
        path: PathBuf,
        ssh_config: Option<SshConnectionConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let load_gen = self.begin_load(&tab_id);

        self.open_file_with_content(
            OpenFileRequest {
                tab_id: tab_id.clone(),
                path_str: path_str.clone(),
                content: String::new(),
                path: path.clone(),
                ssh_config: ssh_config.clone(),
                encoding: FileEncoding::Utf8,
                read_only: false,
                is_loading: true,
                live_mode: false, // 图片没有实时 md 形态
            },
            window,
            cx,
        );

        let load_image: ImageLoader = if let Some(config) = ssh_config {
            Arc::new(move || {
                let bytes = crate::ssh::sftp_fs::read_file_bytes(&config, &path_str)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "Empty file".to_string())?;
                crate::editor::image_viewer::load_image_from_bytes(&bytes, Path::new(&path_str))
                    .map_err(|e| e.to_string())
            })
        } else {
            let path_for_task = path.clone();
            let path_for_log = path_str.clone();
            Arc::new(move || {
                let bytes = std::fs::read(&path_for_task).map_err(|e| e.to_string())?;
                crate::editor::image_viewer::load_image_from_bytes(&bytes, &path_for_task)
                    .map_err(|e| format!("{}: {}", path_for_log, e))
            })
        };

        self.spawn_image_load(tab_id, load_gen, load_image, window, cx);
    }

    pub(super) fn spawn_image_load(
        &mut self,
        tab_id: String,
        load_generation: u64,
        load_image: ImageLoader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_handle = window.window_handle();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            loop {
                let still_current = weak
                    .update(cx, |this, _cx| {
                        this.is_load_current(&tab_id, load_generation)
                            && this.open_files.iter().any(|f| f.id == tab_id)
                    })
                    .unwrap_or(false);
                if !still_current {
                    let _ = weak.update(cx, |this, _cx| {
                        if this.is_load_current(&tab_id, load_generation) {
                            this.loading_gens.remove(&tab_id);
                        }
                    });
                    break;
                }

                let load_image = load_image.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { load_image() })
                    .await;

                match result {
                    Ok((image, size)) => {
                        let _ = weak.update(cx, |this, cx| {
                            if !this.is_load_current(&tab_id, load_generation) {
                                return;
                            }
                            this.loading_gens.remove(&tab_id);
                            // 图片没有行列概念：丢弃可能残留的跳转。
                            this.pending_jumps.remove(&tab_id);
                            this.pending_anchors.remove(&tab_id);
                            this.pending_lsp_jumps.remove(&tab_id);
                            if let Some(file) = this.open_files.iter_mut().find(|f| f.id == tab_id)
                            {
                                file.is_loading = false;
                                if let Some(viewer) = file.image() {
                                    viewer.update(cx, |viewer, cx| {
                                        viewer.set_image(image, size, cx);
                                    });
                                }
                                this.tab_bar.update(cx, |tab_bar, cx| {
                                    tab_bar.modify_tab(
                                        &tab_id,
                                        |tab| {
                                            tab.icon =
                                                Some(file_icon_or_default(Path::new(&file.path)));
                                            tab.is_loading = false;
                                        },
                                        cx,
                                    );
                                });
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(msg) => {
                        let still_current = weak
                            .update(cx, |this, _cx| {
                                this.is_load_current(&tab_id, load_generation)
                                    && this.open_files.iter().any(|f| f.id == tab_id)
                            })
                            .unwrap_or(false);
                        if !still_current {
                            break;
                        }

                        log::warn!("加载图片失败: {}", msg);
                        let close = match cx.update_window(window_handle, |_view, window, cx| {
                            window.prompt(
                                gpui::PromptLevel::Warning,
                                "加载图片失败",
                                Some(&format!("无法加载图片:\n{}\n\n重试或关闭标签页?", msg)),
                                &["重新加载", "关闭标签页"],
                                cx,
                            )
                        }) {
                            Ok(promise) => promise.await.unwrap_or(1) != 0,
                            Err(_) => true,
                        };

                        if close {
                            let _ = weak.update(cx, |this, cx| {
                                if this.is_load_current(&tab_id, load_generation) {
                                    this.loading_gens.remove(&tab_id);
                                    this.close_file_direct(&tab_id, cx);
                                }
                                cx.notify();
                            });
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    pub(super) fn open_file_with_content(
        &mut self,
        request: OpenFileRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 收起面板时打开文件（文件树新建 tab、链接跳转、对比视图等路径）也自动展开。
        if self.collapsed {
            self.expand_editor(cx);
        }
        let OpenFileRequest {
            tab_id,
            path_str,
            content,
            path,
            ssh_config,
            encoding,
            read_only,
            is_loading,
            live_mode,
        } = request;
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&path_str)
            .to_string();
        // 实时 md tab 加后缀标识，避免与同名的普通文件混淆。
        let label = if live_mode {
            format!("{} (实时)", label)
        } else {
            label
        };
        let is_image = crate::editor::image_viewer::is_image_file(&path);
        let language = guess_language_from_extension(&path);

        let detected_indent = if !is_image && !is_loading {
            let local_path = if ssh_config.is_none() {
                Some(path.as_path())
            } else {
                None
            };
            Some(crate::editor::indent_detect::resolve_indent_config(
                local_path,
                &content,
                crate::components::input::TabSize::default(),
            ))
        } else {
            None
        };

        let editor_state = cx.new(|cx| {
            let mut state = InputState::new_code_editor(language.clone(), window, cx);
            if let Some(ref indent) = detected_indent {
                state.tab_size = indent.tab_size;
            }
            state.set_value(&content, window, cx);
            state.disabled = is_image || is_loading || read_only;
            // 普通文件标签：行首 git 色条可点击展开 hunk
            // （diff 视图自己的编辑器已是展开态，保持默认 false）。
            state.set_git_expandable(true);
            // vim 状态随 tab 创建（`new_code_editor` 内）：每个 tab 一个
            // InputState，模式因此天然隔离。只有代码编辑器接受 vim，且开关
            // 关闭时不装——普通输入框永远不该拿到 vim 状态。
            state
        });

        // 相对图片引用的基准：文档目录优先，项目/工作区根兜底。
        let workspace_root = self.sidebar_workspace_root(cx);
        let md_image_ctx = if ssh_config.is_none() {
            crate::editor::md_image::ImageContext {
                doc_dir: path.parent().map(std::path::Path::to_path_buf),
                roots: Self::md_image_roots(&path, workspace_root.as_deref()),
            }
        } else {
            crate::editor::md_image::ImageContext::default()
        };

        let is_live_file =
            live_mode && !is_image && path.extension().and_then(|e| e.to_str()) == Some("md");
        let live = if is_live_file {
            let content_clone = content.clone();
            let live_doc_path = path.clone();
            let roots = md_image_ctx.roots.clone();
            Some(cx.new(|cx| {
                crate::editor::markdown_live::LiveMarkdownView::with_text(&content_clone, cx)
                    .read_only(read_only)
                    .doc_path(&live_doc_path)
                    .image_roots(roots)
            }))
        } else {
            None
        };

        // Re-render the Editor when this editor's InputState changes
        // (search matches / cursor): the popups are rendered by EditorInput,
        // which only re-renders when the Editor does.
        let sync_tab_id = tab_id.clone();
        if let Some(live) = live.clone() {
            // Live tab：脏标记 + 影子 InputState 同步由 Change 事件驱动；
            // 链接点击（外链/相对路径/wikilink）走 LinkClick。
            let live_tab_id = sync_tab_id.clone();
            self.editor_state_subscriptions.insert(
                sync_tab_id.clone().into(),
                cx.subscribe_in(
                    &live,
                    window,
                    move |this,
                          _live_entity,
                          event: &crate::editor::markdown_live::LiveViewEvent,
                          window,
                          cx| match event {
                        crate::editor::markdown_live::LiveViewEvent::Change { version } => {
                            this.on_live_change(&live_tab_id.clone().into(), *version, cx);
                        }
                        crate::editor::markdown_live::LiveViewEvent::LinkClick(target) => {
                            this.on_live_link_click(
                                &live_tab_id.clone().into(),
                                target,
                                window,
                                cx,
                            );
                        }
                    },
                ),
            );
        } else {
            self.editor_state_subscriptions.insert(
            sync_tab_id.clone().into(),
            cx.observe(&editor_state, move |this, state_entity, cx| {
                // 未保存标记：仅在文本版本变化时重新比较（O(1) 闸门，
                // 避免每次光标移动 / 重绘都对整个缓冲区做全量比较）。
                let text_version = state_entity.read(cx).text_version;
                let idx = this
                    .open_files
                    .iter()
                    .position(|f| f.id.as_ref() == sync_tab_id.as_str());
                if let Some(idx) = idx
                    && this.open_files[idx].last_checked_text_version != text_version
                {
                    let dirty = this.file_is_dirty(&this.open_files[idx], cx);
                    this.open_files[idx].last_checked_text_version = text_version;
                    if this.open_files[idx].dirty != dirty {
                        this.open_files[idx].dirty = dirty;
                        if dirty
                            && this.preview_file_id.as_deref() == Some(sync_tab_id.as_str())
                        {
                            this.preview_file_id = None;
                        }
                        this.sync_tab_modified(&sync_tab_id, dirty, cx);
                    }
                    // LSP 文档同步：只在文本真的变了时发 didChange。
                    // 放在这个 O(1) 闸门内，避免每次光标移动都触发一轮
                    // 防抖任务（防抖本身也会救，但省掉更干净）。
                    let text = this.open_files[idx].editor_state.read(cx).text().clone();
                    if let Some(session) = this.open_files[idx].lsp.as_mut() {
                        session.on_text_changed(&text, cx);
                    }
                    // 自动补全：只在光标处于标识符内时触发。
                    // 不对每次击键都请求——否则敲注释/字符串也会打服务器，
                    // 而且候选会一直闪。
                    //
                    // 两个守卫任一不满足都会静默跳过，而「打字完全没有反应」
                    // 正是最难查的一类问题，所以未命中时要说清是哪一条挡住的。
                    let has_session = this.open_files[idx].lsp.is_some();
                    let is_active =
                        this.active_file_id.as_deref() == Some(sync_tab_id.as_str());
                    // 每次击键都会走到（没有会话 / 不是当前标签是常态）：
                    // release 默认 Info 级，用 info 会把每次击键都写进日志文件。
                    if !(has_session && is_active) {
                        log::debug!(
                            "lsp: 跳过自动补全 has_session={has_session} is_active_tab={is_active} (active={:?} this={sync_tab_id})",
                            this.active_file_id
                        );
                    }
                    if has_session && is_active {
                        let editor = this.open_files[idx].editor_state.clone();
                        // 只有**用户键入**才驱动自动补全。粘贴/撤销/重做/
                        // 格式化/接受补全也会改文本，但那时弹窗属于
                        // 「时机不对」：VSCode 的 quick suggestions 与 Zed 的
                        // `trigger_completion_on_input` 都只由输入事件驱动。
                        if !editor.read(cx).last_edit_from_input() {
                            log::debug!("lsp: 文本变化不是用户键入，跳过自动补全并收起菜单");
                            this.completion.hide_in(&editor, cx);
                        } else {
                            // 先用**已有候选**按新前缀本地过滤：LSP 往返通常
                            // 几十到几百毫秒，只等新响应会让菜单在这段时间里
                            // 继续展示与当前输入不匹配的旧候选。
                            this.completion.refilter(&editor, cx);
                            // 触发判定（对照 Zed 的 `completion_query` 与
                            // `completion_triggers`）：
                            // 1. 光标前是「词字符」→ 按标识符补全；
                            // 2. 或者刚输入的字符是**服务器声明的触发字符**
                            //    （`completionProvider.triggerCharacters`，如
                            //    Rust 的 `:`、CSS 的 `@`）→ 带 triggerCharacter
                            //    请求，服务器据此返回对应类别的候选。
                            let client = this.active_lsp_client(cx);
                            // 光标前一字符必须走 `char_before`：它用 `RopeExt`
                            // 做边界吸附。`text.char_at(cursor - 1)` 在光标跟在
                            // 中文/emoji 后面时会落在字符中间并 panic。
                            let prev_char =
                                char_before(editor.read(cx).text(), editor.read(cx).cursor());

                            // 服务器声明的触发字符：直接问客户端判定，不再每键
                            // 克隆一份 `Vec<String>` 触发字符表。
                            let trigger_character = prev_char
                                .filter(|c| {
                                    client.as_ref().is_some_and(|cl| cl.is_completion_trigger(*c))
                                })
                                .map(|c| c.to_string());

                            let in_identifier = prev_char
                                .map(|c| {
                                    crate::editor::lsp::features::char_kind(
                                        c,
                                        crate::editor::lsp::features::DEFAULT_EXTRA_WORD_CHARS,
                                    ) == crate::editor::lsp::features::CharKind::Word
                                })
                                .unwrap_or(false);

                            if !in_identifier && trigger_character.is_none() {
                                // 光标离开标识符且非触发字符：收起候选
                                // （比如刚打完空格）。
                                this.completion.hide_in(&editor, cx);
                            } else {
                                // 菜单已可见、服务器声明结果完整
                                // （`isIncomplete=false`）且仍是同一个词时，
                                // 继续输入只需本地过滤。每键都请求会让在飞
                                // 响应互相作废，表现就是菜单闪烁/迟迟不出现。
                                //
                                // **退格不重发**：光标左移说明用户在删字，
                                // 服务器在更短的前缀下的结果集是当前结果的
                                // 超集，本地过滤就够了。VSCode 同样不在退格
                                // 时发请求（`quickSuggestions` 只跟正向输入）。
                                // 旧口径把退格也算「输入」，于是每个退格都
                                // 多一次完整往返。
                                let is_deleting = editor.read(cx).cursor() < this.completion.anchor();
                                let needs_request = trigger_character.is_some()
                                    || (!is_deleting
                                        && (!this.completion.is_visible()
                                            || this.completion.incomplete()
                                            || this.completion.is_stale()));
                                if needs_request {
                                    let uri =
                                        this.active_lsp_session().map(|s| s.uri().clone());
                                    // 处在标识符里打字时每键一次，降为 debug。
                                    log::debug!(
                                        "lsp: 补全请求 in_identifier={in_identifier} trigger={trigger_character:?} visible={} incomplete={} stale={} 有session={}",
                                        this.completion.is_visible(),
                                        this.completion.incomplete(),
                                        this.completion.is_stale(),
                                        uri.is_some()
                                    );
                                    if let Some(uri) = uri {
                                        // 待发的 didChange 一起带上：请求发出前
                                        // 必须先让服务器看到当前文本。
                                        let pending_sync = this
                                            .active_lsp_session_mut()
                                            .and_then(|s| s.take_pending_change());
                                        this.completion.trigger_auto(
                                            &editor,
                                            client,
                                            uri,
                                            trigger_character,
                                            pending_sync,
                                            cx,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                // 只是移动了光标（点击 / 方向键 / 拖选），或文本变了但
                // 没走到上面的补全分支：菜单必须立刻收起。`drain_lsp_results`
                // 里的 `validate` 只在 Editor 重新渲染时跑，而光标移动通常
                // 只让 InputState 重绘，不保证 Editor 也重绘——菜单会视觉上
                // 「粘」在原地，此时按 Enter 还会按新光标位置确认旧候选。
                //
                // **这里只能在自己真的改了 Editor 级状态时 notify。**
                //
                // 曾经的实现在本回调末尾无条件 `cx.notify()`，于是每次击键都
                // 额外把整个 `Editor` 标记为脏：`Editor::render` 856 行全部重跑
                // （tab 栏、状态栏、所有面板、`drain_lsp_results`、三个 LSP
                // 位置闸门）。用户看到的就是「敲一个字整页闪一下」。
                //
                // 失效传播是**向上**的（`window.rs:2252` 的 `mark_view_dirty`
                // 会沿 `view_path_reversed` 标记所有祖先），而 `Editor` 是
                // `InputState` 的祖先，所以这里每多一次 notify，代价都比
                // `InputState` 自己的那次高一个数量级。`InputState` 已经把
                // 文字重绘过了，Editor 外壳没有新信息可画。
                if this.active_file_id.as_deref() == Some(sync_tab_id.as_str())
                    && this.completion.is_visible()
                {
                    let cursor = state_entity.read(cx).cursor();
                    if this.completion.anchor() != cursor {
                        // `hide_in` 自己负责 notify（它会清掉 `InputState`
                        // 上的快照，必须重绘一次），这里不再重复。
                        this.completion.hide_in(&state_entity, cx);
                    }
                }
                this.refresh_problems_view(cx);
            }),
        );
        }

        let image = if is_image {
            Some(cx.new(crate::editor::image_viewer::ImageViewer::new))
        } else {
            None
        };

        if self.open_files.is_empty() {
            self.begin_open_animation();
        }
        self.open_files.push(EditorFile {
            id: tab_id.clone().into(),
            path: path_str,
            label: label.clone(),
            ssh_config,
            editor_state,
            original_content: content.clone(),
            encoding,
            read_only,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: false,
            content: if let Some(image) = image {
                TabContent::Image(image)
            } else if let Some(live) = live {
                TabContent::Live(live)
            } else {
                TabContent::Code
            },
            lsp: None,
        });

        let is_local = self
            .open_files
            .last()
            .map(|f| f.ssh_config.is_none())
            .unwrap_or(true);
        if is_local {
            Self::watch_file(&path, cx);
        } else {
            // 关键防御：用 let-else 替代双重 unwrap，避免并发变更导致 panic。
            // 若状态不一致则降级为不监听，文件仍可正常打开编辑。
            let Some(last) = self.open_files.last() else {
                return;
            };
            let Some(ssh_config) = last.ssh_config.clone() else {
                Self::watch_file(&path, cx);
                return;
            };
            let fs = Arc::new(RemoteFileSystem::new(ssh_config));
            Self::watch_remote_file(&path, fs, cx);
        }

        let tab_icon = if is_loading {
            Some(Icon::Loader)
        } else {
            Some(file_icon_or_default(&path))
        };
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.add_tab(
                TabItem::new(&tab_id, &label)
                    .with_icon(tab_icon)
                    .with_loading(is_loading),
                cx,
            );
        });

        // LSP：标签建好后异步接语言服务器（本地与远端都接）。
        // 加载中的文件没有内容，等加载完成再接（见 `finish_file_load`）。
        if !is_loading {
            self.start_lsp_for_tab(&tab_id, cx);
        }

        self.switch_to_file(&tab_id, cx);
        cx.notify();
    }

    /// 收敛 [`Self::lsp_jump_roots`]：只留还开着的标签，外加刚记下的 `keep`。
    ///
    /// 每条记录的作用只在「目标文件被打开并接上 LSP」那一刻——之后归属就存在
    /// 会话自己的 `server_root` 里了，表里这份只是留给「同一文件再次打开」用的。
    /// 长会话里反复跳转会让它无界增长（每个落点一条），所以超过标签数一截就扫
    /// 一遍；没超过就不扫，免得每次跳转都重建一遍路径集合。
    ///
    /// 匹配只看路径、不看主机：同一台主机上的同一个路径才是同一个文件，而
    /// 关掉的标签已经不存在，留着哪条主机的记录都没用。
    pub(super) fn prune_lsp_jump_roots(&mut self, keep: &LspJumpRootKey) {
        if self.lsp_jump_roots.len() <= self.open_files.len() + 8 {
            return;
        }
        let open_paths: HashMap<String, ()> = self
            .open_files
            .iter()
            .map(|f| (f.path.to_string(), ()))
            .collect();
        let keep = keep.clone();
        self.lsp_jump_roots
            .retain(|key, _| *key == keep || open_paths.contains_key(&key.0));
    }

    /// 为一个标签接上语言服务器（本地或远端）。
    ///
    /// 全流程异步且可失败：拿到服务器后 didOpen，再订阅诊断。任何一步失败
    /// 都只记日志，编辑器退回纯 tree-sitter 状态（诊断仍由语法树产出）。
    pub(super) fn start_lsp_for_tab(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        // 测试可关掉 LSP 接入：`server_for_key` 会 `smol::spawn` 到全局
        // 执行器（真实线程），而 gpui 的 `TestScheduler` 会把「其它线程有活动」
        // 判为非确定性并 abort 整个测试二进制。测试关心的是跳转/打开逻辑，
        // 不需要真实语言服务器。
        #[cfg(test)]
        if TEST_DISABLE_LSP.with(|f| f.get()) {
            return;
        }
        let Some(idx) = self.open_files.iter().position(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // 图片、diff 视图不走 LSP（没有可分析的文本内容）。
        // 远程文件**走**：服务器跑在那台主机上，见 `LspSession` 的 ssh_config。
        if self.open_files[idx].image().is_some()
            || self.open_files[idx].diff().is_some()
            || self.open_files[idx].log().is_some()
            || self.open_files[idx].problems().is_some()
        {
            return;
        }
        let language = self.open_files[idx]
            .editor_state
            .read(cx)
            .language()
            .map(|l| l.to_string())
            .unwrap_or_default();
        if language.is_empty() {
            return;
        }
        let path = PathBuf::from(&self.open_files[idx].path);
        // 远端主机的配置：None 表示本地文件。
        let ssh_config = self.open_files[idx].ssh_config.clone();
        // 把这台主机（本机或远端）的候选链交给后台探一次（见 `warm_lsp_chain`）。
        // 本函数跑在 UI 线程，而下面紧接着要判「该不该给 chip 占位」——那里
        // 只读缓存，第一次多半还不知道，占位先挂着，探完 notify 再补名字；
        // 探完若发现一个候选都没有，`reconcile_lsp_placeholder` 会把占位收回。
        self.warm_lsp_chain(&language, ssh_config.as_ref(), true, cx);
        // 跳转打开的文件（`.pyi` 存根、依赖源码……）该挂哪个根**已经知道**了：
        // 用发起跳转的那个会话的根，别让落点自己另算一个（见 `lsp_jump_roots`）。
        let jump_root = self
            .lsp_jump_roots
            .get(&lsp_jump_root_key(
                &self.open_files[idx].path,
                ssh_config.as_ref(),
            ))
            .cloned();
        // 远端标签：项目根还不知道就先挂起，别在 UI 线程上等那趟往返。
        //
        // `ServerKey.root` 是进程身份的一部分，而远端的根只能在那台机器上探
        // （逐个父目录 `stat` 找 `Cargo.toml`/`pyproject.toml` 之类的标记）。
        // 下面 `session.connect` 会经 `key_for_file` 走到它，本机文件
        // 是一次 `Path::exists`，远端则是一次同步 SSH 往返——主机慢或不通时，
        // 打开文件这一步就是十几秒的界面冻结。
        //
        // 挂起不等于放弃：探测交给后台，落地后重走本函数。终止性由
        // `remote_project_root` 保证——每条出路要么缓存根，要么记下「这次问不到」
        // 的失败，两者都让 `remote_root_is_known` 返回真，第二次就不再 defer。
        // 那时若仍没有根，`root_for` 退回路径本身的目录（与之前行为一致）。
        //
        // 已经带着根来的（`jump_root`）不在这条路上：既不用探，也就不会挂起。
        if jump_root.is_none()
            && let Some(ssh) = ssh_config.as_ref()
            && !crate::editor::lsp::project::remote_root_is_known(ssh, &self.open_files[idx].path)
        {
            // 已经有一次探测在飞：等它落地后由那边的回调重走本函数。
            // **不能落到下面的 `connect`**——那里的 `key_for_file` 会在
            // UI 线程上做同一趟同步往返，正是这条挂起逻辑要避免的。
            if self.pending_root_attach.iter().any(|t| t == tab_id) {
                return;
            }
            self.pending_root_attach.push(tab_id.to_string());
            let path_for_probe = self.open_files[idx].path.clone();
            let ssh_for_probe = ssh.clone();
            let tab = tab_id.to_string();
            log::debug!("lsp(remote): deferring attach for {tab} until project root is known");
            cx.spawn(async move |this, cx| {
                cx.background_spawn(async move {
                    crate::editor::lsp::project::remote_project_root(
                        &ssh_for_probe,
                        &path_for_probe,
                    );
                })
                .await;
                let Some(entity) = this.upgrade() else {
                    return;
                };
                entity.update(cx, |editor, cx| {
                    editor.pending_root_attach.retain(|t| t != &tab);
                    editor.start_lsp_for_tab(&tab, cx);
                });
            })
            .detach();
            return;
        }
        // 记下路径与语言：跨文件跳转时用前者判断「是不是同一个文件」，
        // 补全算词边界时用后者（`./`、`-`、`:` 在不同语言里含义不同）。
        self.open_files[idx].editor_state.update(cx, |state, _| {
            state.set_lsp_file_path(path.display().to_string());
            state.set_completion_language_id(Some(&language));
        });
        let editor = self.open_files[idx].editor_state.downgrade();

        let Some(mut session) =
            crate::editor::lsp::session::LspSession::new(&path, &language, editor, ssh_config)
        else {
            return;
        };
        // 目标主机配置：从会话里取（`ssh_config` 的所有权已交给会话）。
        // 下面两处都要按它判定——「有没有服务器」与「失败时报哪个命令名」。
        let tab_ssh_config = session.ssh_config().cloned();
        // 跳转打开的文件：挂回**发起跳转的那个服务器**。
        if let Some(root) = jump_root {
            session.set_server_root(root);
        }
        let Some(rx) = session.connect(cx) else {
            // 拿不到服务器。三种原因里只有一种要在状态栏上占位：
            //
            // - 默认关闭（`lsp.enabled = false`）或用户手动停过 → 占位显示
            //   服务器名，chip 可点，点开菜单就能启动；
            // - 这门语言没有可配的服务器 → 真的没有 LSP，不占位（否则
            //   每个 .txt 文件旁边都挂一盏点不动的灯）；
            // - 之前启动失败 → 由 `Failed` 分支自己记账，不在这条路上。
            //
            // 分界靠「目标主机上有没有一个能跑起来的候选」：远端标签要问
            // 那台机器，否则本机装了 pyright、远端什么都没装时也会显示
            // 「未启动」，用户点了启动只会失败。
            let has_server = crate::editor::lsp::LspManager::language_has_server_on(
                cx,
                &language,
                tab_ssh_config.as_ref(),
            );
            log::info!("lsp: no server for {language} ({path:?}), has_server={has_server}");
            if has_server {
                self.open_files[idx].editor_state.update(cx, |state, _| {
                    state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::NotStarted));
                });
            }
            return;
        };
        log::debug!("lsp: connecting {language} for {path:?}");
        // 状态栏：进程已 spawn，正在握手。
        self.open_files[idx].editor_state.update(cx, |state, _| {
            state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::Starting));
        });
        // 失败原因要按**目标主机**挑命令名（见下面）。远端标签的 ssh_config
        // 从会话里取——会话是唯一同时拿着路径与主机配置的地方。
        // 必须在 `lsp = Some(session)` 之前取：那次移动之后就拿不到了。
        let status_ssh_config = tab_ssh_config;
        self.open_files[idx].lsp = Some(session);

        // 等服务器就绪（spawn + initialize 握手）。
        let tab_id = tab_id.to_string();
        let language_for_status = language.clone();

        cx.spawn(async move |this, cx| {
            let client = rx.recv().await.ok().flatten();
            let Some(client) = client else {
                // 启动失败：状态栏给出可读原因，而不是停在「启动中」。
                let _ = this.update(cx, |this, cx| {
                    let Some(idx) = this.open_files.iter().position(|f| f.id.as_ref() == tab_id)
                    else {
                        return;
                    };
                    // 指名具体命令：只说「rust 服务器启动失败」，用户不知道
                    // 缺的是哪个二进制。**不断言原因**——这条分支同时覆盖
                    // 「二进制不存在」与「握手失败/服务器立刻退出」，写成
                    // 「找不到 X」在后者上是错的。精确原因在日志里。
                    //
                    // 按目标主机挑命令名：远端启动失败时报的必须是那台机器上
                    // 实际尝试的那个（候选链挑中的），而不是本机装的那个。
                    let reason = match crate::editor::lsp::LspManager::configured_command_on(
                        cx,
                        &language_for_status,
                        status_ssh_config.as_ref(),
                    ) {
                        Some(command) => format!("{command} 启动失败"),
                        None => format!("{language_for_status} 服务器启动失败"),
                    };
                    this.open_files[idx].editor_state.update(cx, |state, _| {
                        state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::Failed {
                            reason,
                        }));
                    });
                    cx.notify();
                });
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let Some(idx) = this.open_files.iter().position(|f| f.id.as_ref() == tab_id) else {
                    return;
                };
                let text = this.open_files[idx].editor_state.read(cx).text().clone();
                // 先克隆实体句柄：下面要可变借 `lsp`，同时借 `open_files`
                // 会撞借用检查。
                let editor = this.open_files[idx].editor_state.clone();
                let file_path = this.open_files[idx].path.clone();
                let Some(session) = this.open_files[idx].lsp.as_mut() else {
                    return;
                };
                log::debug!("lsp: didOpen {file_path} ({} bytes)", text.len());
                session.on_connected(client, &text);
                // 新会话的版本从 0 重新开始：清掉旧会话的诊断与版本门控，
                // 否则旧 applied version 会把新服务器的诊断全判为过期。
                editor.update(cx, |state, _| state.reset_lsp_diagnostics());
                // 诊断监听要在会话拿到 client 之后建。
                session.spawn_diagnostic_listener(&editor, cx);
                // 握手完成 → 就绪。若服务器随后开始索引，它会用
                // `$/progress` 把状态推成 Working。
                editor.update(cx, |state, _| {
                    state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::Ready {
                        errors: 0,
                        warnings: 0,
                    }));
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn switch_to_file(&mut self, id: &str, cx: &mut Context<Self>) {
        // 收起面板后再次打开/切换文件时自动展开，文件树点击/链接跳转都能回到编辑器。
        if self.collapsed && self.open_files.iter().any(|f| f.id.as_ref() == id) {
            self.expand_editor(cx);
        }
        // 切 tab 前收起旧 tab 的补全菜单：`CompletionState` 挂在 Editor 上
        // （不随 tab 走），不清的话菜单锚点/替换区间会属于旧文件，确认时
        // 把候选插进新文件。点当前 tab 不算切换，保留菜单。
        if self.active_file_id.as_deref() != Some(id) {
            self.stop_goto_link_probe();
            if let Some(previous) = self.active_text_editor(cx) {
                // Cmd/Ctrl 跳转下划线属于旧标签，切走后不能留着。
                previous.update(cx, |state, cx| state.set_goto_link_range(None, cx));
                self.completion.hide_in(&previous, cx);
            }
            // 菜单锚在旧标签的光标上；切标签后不能继续挂在原处。
            self.code_action_menu = None;
            self._code_action_menu_subscription = None;
            self.code_action_menu_position = None;
            self.code_action_restore_focus = false;
        }
        self.active_file_id = Some(id.into());
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.set_active_tab(id, cx);
        });
        if id == crate::editor::problems::PROBLEMS_TAB_ID {
            self.refresh_problems_view(cx);
        }
        cx.notify();
    }

    /// 判断文件当前是否有未保存的修改（编辑器文本 vs 磁盘基线）。
    pub(super) fn file_is_dirty(&self, file: &EditorFile, cx: &mut App) -> bool {
        // 日志/问题标签是只读输出，不参与未保存确认。
        if file.log().is_some() || file.problems().is_some() {
            return false;
        }
        let state = file.editor_state.read(cx);
        // 保存时 `save_text_to_file` 会按原文件风格统一 `\r\n` / `\n`，因此
        // 行尾字节差异不算未保存修改。普通编辑器若按精确字节比较，在 CRLF
        // 文件里按 Enter（`InputState` 插入 `\n`）保存后，混合行尾缓冲区与
        // 归一化后的基线永远不相等，标签会一直显示未保存。
        //
        // `text_eq_ignoring_cr` 自带逐字节相等的快路径，不构造 `value()` 的
        // 全文副本；live 标签也走同一口径（其影子文本本来就剥掉了 `\r`）。
        !state.text_eq_ignoring_cr(&file.original_content)
    }

    /// 同步标签栏的未保存标记。
    /// 后台计算 Git 行变更标记（HEAD → 工作区）并写入编辑器状态。
    ///
    /// 在文件加载完成与保存成功后调用：标记反映磁盘状态，因此无需
    /// 随击键重算（未保存的缓冲区修改不属于工作区 diff）。
    pub(super) fn refresh_git_marks(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // 日志/问题标签没有磁盘文件，跳过 Git 行标记。
        if file.log().is_some() || file.problems().is_some() {
            return;
        }
        let path = file.path.clone();
        let ssh_config = file.ssh_config.clone();
        let weak = cx.entity().downgrade();
        let tab_id = tab_id.to_string();

        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let is_local = ssh_config.is_none();
                    // find_local 以该路径为 git 子进程的 current_dir：必须传目录，
                    // 传文件路径会让 spawn 直接 ENOENT（编辑器色条因此从未加载）。
                    let anchor = std::path::Path::new(&path)
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| std::path::PathBuf::from(&path));
                    let repo = match GitRepository::find(&anchor, is_local, ssh_config) {
                        Ok(Some(repo)) => repo,
                        Ok(None) => {
                            log::debug!("git marks: not a git repo: {path:?}");
                            return None;
                        }
                        Err(e) => {
                            log::debug!("git marks: find failed: {e}");
                            return None;
                        }
                    };
                    // 仓库相对路径：git show HEAD:<rel> 在仓库根目录下执行
                    let rel = match path.strip_prefix(repo.root()) {
                        Some(rel) => rel,
                        None => {
                            log::debug!(
                                "git marks: strip_prefix failed root={:?} path={path:?}",
                                repo.root()
                            );
                            return None;
                        }
                    };
                    let rel = rel.trim_start_matches('/');
                    if rel.is_empty() {
                        log::debug!("git marks: empty rel");
                        return None;
                    }
                    let (old, new) = match repo.diff_file_contents(rel) {
                        Ok(v) => v,
                        Err(e) => {
                            log::debug!("git marks: diff_file_contents err {e} rel={rel}");
                            return None;
                        }
                    };
                    Some(compute_git_diff_summary(&old, &new))
                })
                .await;
            let Some(summary) = result else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if let Some(file) = this.open_files.iter().find(|f| f.id.as_ref() == tab_id) {
                    file.editor_state.update(cx, |state, cx| {
                        state.set_git_diff(summary, cx);
                    });
                }
            });
        })
        .detach();
    }

    /// 按文件路径刷新 Git 行标记（可能对应多个标签页）。
    ///
    /// 供外部通知使用：Git 面板 stage / unstage 会改变暂存区，从而使
    /// HEAD → 工作区的 diff 结果变化，已打开文件的行标记需要重算。
    ///
    /// 注意路径形态：Git 面板发的是仓库相对路径（如 `src/main.rs`），
    /// 而普通编辑标签存的是绝对路径——后缀匹配才能命中；diff 标签存的
    /// 恰好是相对路径，用精确匹配。
    pub fn refresh_git_marks_for_path(&mut self, path: &str, cx: &mut Context<Self>) {
        let suffix = format!("/{path}");
        let ids: Vec<gpui::SharedString> = self
            .open_files
            .iter()
            .filter(|f| f.path == path || f.path.ends_with(suffix.as_str()))
            .map(|f| f.id.clone())
            .collect();
        for id in ids {
            self.refresh_git_marks(&id, cx);
        }
    }

    /// 刷新所有普通编辑标签的 Git 行标记。
    ///
    /// 提交 / amend 后 HEAD 前移，所有已打开文件相对 HEAD 的差异整体过期
    /// （刚提交完的文件不应继续显示满屏“已修改”色条）。StageFile 等
    /// 事件都带路径刷新过标记，唯独 CommitDone 此前没有任何刷新。
    pub fn refresh_all_git_marks(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<gpui::SharedString> = self
            .open_files
            .iter()
            .filter(|f| f.diff().is_none() && f.log().is_none() && f.problems().is_none())
            .map(|f| f.id.clone())
            .collect();
        for id in ids {
            self.refresh_git_marks(&id, cx);
        }
    }

    /// 刷新指定仓库相对路径的 diff 页（放弃更改/提交后 HEAD 或工作区已变）。
    ///
    /// diff tab id 现含仓库标识（见 [`Self::diff_tab_id`]，多仓库同名路径
    /// 不再共用 tab），且以 `/{rel_path}` 结尾——事件只带相对路径，按后缀
    /// 匹配即可命中任意仓库的对应 tab（多命中时多刷一遍，无害）。
    pub fn refresh_diff_for_path(&mut self, path: &str, cx: &mut Context<Self>) {
        let suffix = format!("/{path}");
        for file in self.open_files.iter() {
            if let Some(view) = file.diff().cloned() {
                let combined = view.read(cx).is_combined();
                if combined || file.path == path || file.id.as_ref().ends_with(suffix.as_str()) {
                    view.update(cx, |v, cx| v.refresh(cx));
                }
            }
        }
    }

    /// 刷新所有已打开的 diff 页（提交后 HEAD 整体前移）。
    pub fn refresh_all_diff_views(&mut self, cx: &mut Context<Self>) {
        let views: Vec<Entity<crate::editor::diff::DiffView>> = self
            .open_files
            .iter()
            .filter_map(|f| f.diff().cloned())
            .collect();
        for view in views {
            view.update(cx, |v, cx| v.refresh(cx));
        }
    }

    pub(super) fn sync_tab_modified(&self, tab_id: &str, dirty: bool, cx: &mut Context<Self>) {
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.modify_tab(tab_id, |tab| tab.is_modified = dirty, cx);
        });
        // 本地可写文件脏状态联动崩溃恢复快照：变脏时防抖 1.5s 异步落盘，保存/还原干净时清理。
        #[cfg(not(test))]
        if let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id)
            && file.ssh_config.is_none()
            && !file.read_only
            && file.log().is_none()
            && file.problems().is_none()
            && file.diff().is_none()
        {
            let path = file.path.clone();
            if !dirty {
                cx.background_executor()
                    .spawn(async move {
                        crate::editor::backup::BackupStore::default_store()
                            .remove_backup(&path);
                    })
                    .detach();
            } else {
                let editor_state = file.editor_state.clone();
                let expected_version = editor_state.read(cx).text_version;
                cx.spawn(async move |_, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1500))
                        .await;
                    let snapshot = editor_state.read_with(cx, |state, _| {
                        if state.text_version == expected_version {
                            Some(state.text().to_string())
                        } else {
                            None
                        }
                    });
                    if let Some(content) = snapshot {
                        cx.background_executor()
                            .spawn(async move {
                                let _ = crate::editor::backup::BackupStore::default_store()
                                    .write_backup(&path, &content);
                            })
                            .detach();
                    }
                })
                .detach();
            }
        }
    }

    /// Live 标签的链接点击（`LiveMarkdownView::LinkClick`）：
    /// - 外链走 `safe_open` 白名单（仅 http/https）；
    /// - 文档内相对路径 / `[[wikilink]]` 按当前文档目录解析（本地与远程都支持）；
    /// - 代码位置（`file.rs:12:3` / `#L12C3`）与标题锚点（`#section`）在打开目标后跳转；
    /// - 拒绝目录穿越、`..`、未知协议并提示。
    ///
    /// `window` 由 `subscribe_in` 传入：不能在事件回调里重入 update 去借窗口。
    pub(super) fn on_live_link_click(
        &mut self,
        live_tab_id: &SharedString,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::editor::markdown_live::links::{self, LinkTarget, ResolvedLinkPath};
        let Some((doc_path, ssh_config)) = self
            .open_files
            .iter()
            .find(|f| f.id == *live_tab_id)
            .map(|f| (f.path.clone(), f.ssh_config.clone()))
        else {
            return;
        };
        match links::classify(target) {
            LinkTarget::Anchor(slug) => {
                // 同一文档内锚点：本地与远程 live 标签都直接跳转。
                self.jump_live_tab_to_anchor(live_tab_id, &slug, window, cx);
            }
            LinkTarget::External(url) => {
                crate::utils::safe_open::open_url_safely(&url);
            }
            LinkTarget::Rejected(reason) => {
                self.show_notification(
                    format!("无法打开链接：{reason}"),
                    NotificationKind::Warning,
                    cx,
                );
            }
            LinkTarget::Relative(rel) => match ssh_config {
                Some(config) => {
                    let dir = crate::ssh::sftp_fs::remote_parent(&doc_path).unwrap_or_else(|| {
                        if doc_path.starts_with('/') {
                            "/".to_string()
                        } else {
                            String::new()
                        }
                    });
                    let Some(target) = links::resolve_remote_target(&dir, &rel) else {
                        self.show_notification(
                            format!("已拒绝不安全的链接路径：{rel}"),
                            NotificationKind::Warning,
                            cx,
                        );
                        return;
                    };
                    self.open_live_remote_target(target, config, window, cx);
                }
                None => {
                    let Some(dir) = Path::new(&doc_path).parent().map(Path::to_path_buf) else {
                        self.show_notification(
                            "无法解析相对链接：当前标签没有文档目录",
                            NotificationKind::Warning,
                            cx,
                        );
                        return;
                    };
                    let Some(target) = links::resolve_relative_target(&dir, &rel) else {
                        self.show_notification(
                            format!("已拒绝不安全的链接路径：{rel}"),
                            NotificationKind::Warning,
                            cx,
                        );
                        return;
                    };
                    self.open_live_local_target(PathBuf::from(&target.path), target, window, cx);
                }
            },
            LinkTarget::Wikilink(raw) => match ssh_config {
                Some(config) => {
                    let dir = crate::ssh::sftp_fs::remote_parent(&doc_path).unwrap_or_else(|| {
                        if doc_path.starts_with('/') {
                            "/".to_string()
                        } else {
                            String::new()
                        }
                    });
                    let Some(target) = links::resolve_remote_wikilink_target(&dir, &raw) else {
                        self.show_notification(
                            format!("已拒绝不安全的 wikilink：{raw}"),
                            NotificationKind::Warning,
                            cx,
                        );
                        return;
                    };
                    self.open_live_remote_target(target, config, window, cx);
                }
                None => {
                    let Some(dir) = Path::new(&doc_path).parent().map(Path::to_path_buf) else {
                        self.show_notification(
                            "无法解析 wikilink：当前标签没有文档目录",
                            NotificationKind::Warning,
                            cx,
                        );
                        return;
                    };
                    // 先查文档目录，再以工作区根兜底（跨目录笔记引用）。
                    let fallback_root = self.sidebar_workspace_root(cx);
                    let resolved = links::resolve_wikilink_path(&dir, &raw)
                        .filter(|p| p.is_file())
                        .or_else(|| {
                            fallback_root
                                .as_deref()
                                .and_then(|root| links::resolve_wikilink_path(root, &raw))
                                .filter(|p| p.is_file())
                        });
                    let Some(path) = resolved else {
                        let reason = if links::resolve_wikilink_path(&dir, &raw).is_none() {
                            format!("已拒绝不安全的 wikilink：{raw}")
                        } else {
                            format!("找不到笔记：{raw}")
                        };
                        self.show_notification(reason, NotificationKind::Warning, cx);
                        return;
                    };
                    let parsed = links::parse_relative_target(&raw);
                    let target = ResolvedLinkPath {
                        path: path.to_string_lossy().into_owned(),
                        line: parsed.as_ref().and_then(|p| p.line),
                        col: parsed.as_ref().and_then(|p| p.col),
                        anchor: parsed.as_ref().and_then(|p| p.anchor.clone()),
                    };
                    self.open_live_local_target(path, target, window, cx);
                }
            },
        }
    }

    /// Open a resolved local target (already checked for traversal) and jump
    /// to its line/col or heading anchor.
    pub(super) fn open_live_local_target(
        &mut self,
        path: PathBuf,
        target: crate::editor::markdown_live::links::ResolvedLinkPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !path.is_file() {
            self.show_notification(
                format!("找不到文件：{}", path.display()),
                NotificationKind::Warning,
                cx,
            );
            return;
        }
        if let Some(line) = target.line {
            self.open_file_at_line_col(path, Some(line), target.col, window, cx);
            return;
        }
        let tab_id = Self::local_tab_id(&path);
        self.open_file_at_line_col(path, None, None, window, cx);
        if let Some(anchor) = target.anchor {
            self.jump_live_tab_to_anchor(&tab_id, &anchor, window, cx);
        }
    }

    /// Open a resolved remote target and jump to its line/col or heading
    /// anchor (deferring jumps until async load/cache sync completes).
    pub(super) fn open_live_remote_target(
        &mut self,
        target: crate::editor::markdown_live::links::ResolvedLinkPath,
        config: SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = target.path;
        let live_mode = Self::default_live_mode(Path::new(&path));
        let suffix = if live_mode {
            Self::MARKDOWN_LIVE_SUFFIX
        } else {
            ""
        };
        let tab_id = Self::remote_tab_id(&path, &config, suffix);
        if let Some(line) = target.line {
            self.open_remote_file_at_line_col(path, config, Some(line), target.col, window, cx);
            return;
        }
        self.open_remote_file_at_line_col(path, config, None, None, window, cx);
        if let Some(anchor) = target.anchor {
            self.jump_live_tab_to_anchor(&tab_id, &anchor, window, cx);
        }
    }

    /// live tab 的 `Change` 事件处理（两个订阅点共用）。
    ///
    /// 每击键只做 O(1) 的事：更新标签页的未保存标记（`is_dirty_fast`，不
    /// join 全文），并把「影子 `InputState` 需要同步」登记进
    /// [`Self::pending_live_sync`] + 起一个防抖任务。真正的全文同步在
    /// [`Self::flush_live_shadow`] 里做 —— 影子 `InputState` 只服务于
    /// 保存/切标签页组/关闭确认，live tab 渲染时完全不读它，因此不必跟手。
    pub(super) fn on_live_change(&mut self, live_tab_id: &SharedString, version: u64, cx: &mut Context<Self>) {
        let Some(idx) = self.open_files.iter().position(|f| f.id == *live_tab_id) else {
            return;
        };
        // O(1)：版本号对比，绝不 join 全文。
        let dirty = self.open_files[idx]
            .live()
            .is_some_and(|live| live.read(cx).is_dirty_fast());
        if self.open_files[idx].dirty != dirty {
            self.open_files[idx].dirty = dirty;
            if dirty && self.preview_file_id.as_ref() == Some(live_tab_id) {
                self.preview_file_id = None;
            }
            self.sync_tab_modified(live_tab_id, dirty, cx);
        }
        self.schedule_live_shadow_sync(live_tab_id, version, cx);
        cx.notify();
    }

    /// 登记待同步的影子 `InputState` 版本，并起一个防抖任务。
    ///
    /// 连续击键只会在防抖窗口后同步一次最终文本（中间版本直接跳过）：
    /// 这正是省掉「每次击键一次 `Rope` 重建 + 整篇软换行」的关键。
    pub(super) fn schedule_live_shadow_sync(
        &mut self,
        tab_id: &SharedString,
        version: u64,
        cx: &mut Context<Self>,
    ) {
        self.pending_live_sync.insert(tab_id.clone(), version);
        let tab_id = tab_id.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    Self::LIVE_SHADOW_SYNC_DEBOUNCE_MS,
                ))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.flush_live_shadow(&tab_id, cx);
            });
        })
        .detach();
    }

    /// 把 live 文档的最终文本同步进影子 `InputState`（防抖落地点）。
    ///
    /// 已经是登记时的版本就跳过：说明期间没有新编辑，同步已完成或不需要。
    pub(super) fn flush_live_shadow(&mut self, tab_id: &SharedString, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_live_sync.remove(tab_id) else {
            return;
        };
        let Some(idx) = self.open_files.iter().position(|f| f.id == *tab_id) else {
            return;
        };
        let Some(live) = self.open_files[idx].live().cloned() else {
            return;
        };
        if live.read(cx).text_version() != pending {
            // 期间又有编辑：让那次编辑的防抖任务负责（它已重新登记）。
            return;
        }
        let text = live.read(cx).text();
        self.open_files[idx].editor_state.update(cx, |st, cx| {
            st.set_text(text, cx);
        });
        // 影子状态已是最新 → 脏标记可以按精确口径重算。
        // `is_dirty_fast` 只看版本号，打字后又撤销回原样会误报「已修改」；
        // 这里文本已经拿到，顺手用精确比较把标记收敛回来。
        let dirty = live.read(cx).is_dirty();
        if self.open_files[idx].dirty != dirty {
            self.open_files[idx].dirty = dirty;
            self.sync_tab_modified(tab_id, dirty, cx);
        }
    }

    /// 立即把所有待同步的 live 影子 `InputState` 落盘到最新文本。
    ///
    /// 在「保存 / 切标签页组 / 关闭确认」这些真的会读影子 `InputState` 的
    /// 路径前调用，保证防抖不改变可观测行为。
    ///
    /// 只处理 live tab（数量等于打开的 live 标签数，通常 0~2），且文本相同
    /// 时跳过写入 —— 这些路径都在用户操作上，不在帧路径上。
    pub fn flush_all_live_shadows(&mut self, cx: &mut Context<Self>) {
        // 先兑现登记过的（防抖任务可能还没跑）。
        let ids: Vec<SharedString> = self.pending_live_sync.keys().cloned().collect();
        for id in ids {
            self.flush_live_shadow(&id, cx);
        }
        // 再兜底对齐：登记表为空但 live 文本与影子不一致时（例如防抖任务
        // 在切组时被丢弃）也要写回，保证保存/关闭读到的是最新内容。
        for file in &mut self.open_files {
            let Some(live) = file.live().cloned() else {
                continue;
            };
            let text = live.read(cx).text();
            if file.editor_state.read(cx).text_equals(&text) {
                continue;
            }
            file.editor_state.update(cx, |st, cx| {
                st.set_text(text, cx);
            });
        }
    }

    /// 保存当前激活的标签页（普通编辑文件 / diff 视图）。
    pub(super) fn save_active_file(&mut self, cx: &mut Context<Self>) {
        let Some(active_id) = self.active_file_id.clone() else {
            return;
        };
        self.save_file_by_id(&active_id, cx, false);
    }

    /// 保存指定标签页的编辑文件；`close_after_save` 用于关闭确认弹窗选「保存」后的流程。
    ///
    /// 保存失败时绝不关闭标签页，也绝不清除脏标记：编辑器内容必须保留，
    /// 并通过通知提示用户重试，避免静默丢数据。
    pub(super) fn save_file_by_id(&mut self, tab_id: &str, cx: &mut Context<Self>, close_after_save: bool) {
        self.save_file_by_id_inner(tab_id, cx, close_after_save, false);
    }

    pub(super) fn save_file_by_id_inner(
        &mut self,
        tab_id: &str,
        cx: &mut Context<Self>,
        close_after_save: bool,
        skip_conflict_check: bool,
    ) {
        // 影子 InputState 可能是防抖滞后的：保存前先落盘最新文本。
        self.flush_all_live_shadows(cx);
        let idx = self.open_files.iter().position(|f| f.id.as_ref() == tab_id);
        let Some(idx) = idx else {
            return;
        };

        // 日志/问题标签是只读输出，不写盘。
        if self.open_files[idx].log().is_some() || self.open_files[idx].problems().is_some() {
            return;
        }

        // diff 视图走 DiffView 自己的保存逻辑（基于 Git 后端，本地/远程）。
        if let Some(diff) = self.open_files[idx].diff().cloned() {
            diff.update(cx, |view, cx| view.save(cx));
            return;
        }

        if self.open_files[idx].saving
            || self.open_files[idx].save_conflict_pending
            || self.open_files[idx].is_loading
        {
            return;
        }

        let text = self.open_files[idx]
            .editor_state
            .read(cx)
            .value()
            .to_string();
        let original = self.open_files[idx].original_content.clone();
        let is_live = self.open_files[idx].live().is_some();
        // 编辑器缓冲区与基线按「忽略行尾字节差异」比较：保存本就会统一行尾，
        // CRLF 文件里按 Enter（插入 `\n`）或粘贴另一种行尾不该触发空写盘。
        if content_matches_baseline(&text, &original, true) {
            // 无修改：无需写入磁盘。
            return;
        }

        self.open_files[idx].saving = true;
        cx.notify();

        let path = self.open_files[idx].path.clone();
        let ssh_config = self.open_files[idx].ssh_config.clone();
        let file_encoding = self.open_files[idx].encoding;
        let expected_stamp = self.open_files[idx].remote_stamp.clone();
        let window_handle = self.window_handle;
        let weak = cx.entity().downgrade();
        let tab_id = tab_id.to_string();

        cx.spawn(async move |_, cx| {
            // 后台写入，绝不阻塞 UI 线程（远程 SFTP 可能较慢）。
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(config) = ssh_config.as_ref()
                        && !skip_conflict_check
                    {
                        match check_remote_save_conflict(
                            config,
                            &path,
                            &original,
                            is_live,
                            expected_stamp.as_ref(),
                        ) {
                            Ok(Some(conflict)) => {
                                return SaveAttemptOutcome::Conflict(conflict);
                            }
                            Ok(None) => {}
                            Err(e) => return SaveAttemptOutcome::Failed(e),
                        }
                    }
                    match save_text_to_file(
                        &path,
                        ssh_config.as_ref(),
                        &original,
                        &text,
                        file_encoding,
                    ) {
                        Ok(written) => {
                            let remote_stamp = ssh_config.as_ref().and_then(|config| {
                                crate::ssh::sftp_fs::metadata(config, &path)
                                    .ok()
                                    .map(|meta| {
                                        crate::ssh::sftp_fs::RemoteFileStamp::from(&meta)
                                    })
                            });
                            SaveAttemptOutcome::Saved {
                                written,
                                remote_stamp,
                            }
                        }
                        Err(e) => SaveAttemptOutcome::Failed(e),
                    }
                })
                .await;
            let _ = weak
                .update(cx, |this, cx| {
                    // live 标签的影子文本有 250ms 防抖同步；保存完成前用户若刚
                    // 编辑过，必须先把 live 文档最新文本落进影子，否则下面的
                    // still_dirty 会读到旧文本并误判为已保存（甚至关闭丢改动）。
                    this.flush_all_live_shadows(cx);
                    let Some(ix) =
                        this.open_files.iter().position(|f| f.id.as_ref() == tab_id)
                    else {
                        return;
                    };
                    this.open_files[ix].saving = false;
                    match result {
                        SaveAttemptOutcome::Saved {
                            written,
                            remote_stamp,
                        } => {
                            // 磁盘基线更新为实际写入的内容。保存期间用户可能又
                            // 编辑了：此时必须保持脏标记，并把磁盘基线推进到
                            // 刚写入的内容；否则会把新编辑误标成“已保存”，
                            // 关闭标签时甚至丢掉它们。
                            //
                            // 比较时忽略行尾差异：`written` 已按文件原始行尾
                            // 归一化，而缓冲区可能混有 Enter 插入的 `\n`。
                            let still_dirty = {
                                let state = this.open_files[ix].editor_state.read(cx);
                                !state.text_eq_ignoring_cr(&written)
                            };
                            {
                                let file = &mut this.open_files[ix];
                                file.original_content = written.clone();
                                file.remote_stamp = remote_stamp;
                                file.dirty = still_dirty;
                                if let Some(live) = file.live()
                                    && !still_dirty
                                {
                                    live.update(cx, |view, _cx| view.mark_saved());
                                }
                                if let Some(session) = file.lsp.as_ref() {
                                    // didSave 反映磁盘内容（刚写入的文本），
                                    // 不是保存期间可能继续变化的编辑器缓冲区。
                                    let saved_rope = ropey::Rope::from(written.as_str());
                                    session.on_saved(&saved_rope);
                                }
                                if let Some(config) = &file.ssh_config {
                                    crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                                        .lock()
                                        .insert_file_content(
                                            config,
                                            std::path::Path::new(&file.path),
                                            written,
                                            file_encoding,
                                            true,
                                        );
                                }
                            }
                            this.sync_tab_modified(&tab_id, still_dirty, cx);
                            this.refresh_git_marks(&tab_id, cx);
                            if close_after_save && !still_dirty {
                                this.close_file_direct(&tab_id, cx);
                                return;
                            }
                        }
                        SaveAttemptOutcome::Conflict(conflict) => {
                            if this.open_files[ix].save_conflict_pending {
                                cx.notify();
                                return;
                            }
                            this.open_files[ix].save_conflict_pending = true;
                            let Some(handle) = window_handle else {
                                this.open_files[ix].save_conflict_pending = false;
                                this.show_notification(
                                    "远端文件已被修改，无法弹出确认框；请手动重新打开文件后再保存"
                                        .to_string(),
                                    NotificationKind::Warning,
                                    cx,
                                );
                                cx.notify();
                                return;
                            };
                            let weak_prompt = cx.entity().downgrade();
                            let prompt_tab_id = tab_id.clone();
                            cx.spawn(async move |_, cx| {
                                let (title, detail, answers): (&str, String, &[&str]) =
                                    if conflict.deleted {
                                        (
                                            "远端文件已不存在",
                                            "该文件在远端已被删除或移动。仍要保存并重新创建它吗？"
                                                .to_string(),
                                            &["重新保存", "取消"],
                                        )
                                    } else if conflict.remote_text.is_some() {
                                        (
                                            "文件已被其他程序修改",
                                            "该文件在远端已被其他程序修改，而本地还有未保存的修改。\n\n选择“覆盖保存”会覆盖远端修改；选择“重新加载”会丢弃本地修改并载入远端内容。"
                                                .to_string(),
                                            &["覆盖保存", "重新加载", "取消"],
                                        )
                                    } else {
                                        (
                                            "文件已被其他程序修改",
                                            "该文件在远端已被修改，且内容不是可重新加载的文本。\n\n仍要覆盖保存吗？"
                                                .to_string(),
                                            &["覆盖保存", "取消"],
                                        )
                                    };
                                let answer = match cx.update_window(handle, |_view, window, cx| {
                                    window.prompt(
                                        gpui::PromptLevel::Warning,
                                        title,
                                        Some(&detail),
                                        answers,
                                        cx,
                                    )
                                }) {
                                    Ok(receiver) => receiver.await.unwrap_or(usize::MAX),
                                    Err(_) => usize::MAX,
                                };
                                let _ = weak_prompt.update(cx, |this, cx| {
                                    let Some(file_ix) = this
                                        .open_files
                                        .iter()
                                        .position(|f| f.id.as_ref() == prompt_tab_id.as_str())
                                    else {
                                        return;
                                    };
                                    this.open_files[file_ix].save_conflict_pending = false;
                                    if conflict.deleted {
                                        if answer == 0 {
                                            this.save_file_by_id_inner(
                                                &prompt_tab_id,
                                                cx,
                                                close_after_save,
                                                true,
                                            );
                                        } else {
                                            cx.notify();
                                        }
                                    } else if conflict.remote_text.is_some() {
                                        match answer {
                                            0 => this.save_file_by_id_inner(
                                                &prompt_tab_id,
                                                cx,
                                                close_after_save,
                                                true,
                                            ),
                                            1 => {
                                                let Some(remote_text) = conflict.remote_text.clone() else {
                                                    return;
                                                };
                                                this.open_files[file_ix].original_content =
                                                    remote_text.clone();
                                                this.open_files[file_ix].encoding =
                                                    conflict.remote_encoding;
                                                this.open_files[file_ix].remote_stamp =
                                                    conflict.remote_stamp.clone();
                                                this.open_files[file_ix].dirty = false;
                                                this.open_files[file_ix]
                                                    .editor_state
                                                    .update(cx, |state, cx| {
                                                        state.set_text(remote_text.clone(), cx);
                                                    });
                                                if let Some(live) =
                                                    this.open_files[file_ix].live().cloned()
                                                {
                                                    live.update(cx, |view, cx| {
                                                        view.set_text(&remote_text, cx);
                                                    });
                                                }
                                                if let Some(config) =
                                                    this.open_files[file_ix].ssh_config.clone()
                                                {
                                                    crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                                                        .lock()
                                                        .insert_file_content(
                                                            &config,
                                                            std::path::Path::new(
                                                                &this.open_files[file_ix].path,
                                                            ),
                                                            remote_text,
                                                            conflict.remote_encoding,
                                                            true,
                                                        );
                                                }
                                                this.sync_tab_modified(&prompt_tab_id, false, cx);
                                                this.refresh_git_marks(&prompt_tab_id, cx);
                                                cx.notify();
                                            }
                                            _ => cx.notify(),
                                        }
                                    } else if answer == 0 {
                                        this.save_file_by_id_inner(
                                            &prompt_tab_id,
                                            cx,
                                            close_after_save,
                                            true,
                                        );
                                    } else {
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        }
                        SaveAttemptOutcome::Failed(e) => {
                            this.show_notification(
                                format!("保存失败: {e}"),
                                NotificationKind::Error,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn close_file(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.loading_gens.remove(id);
        // 关闭确认读的是影子 InputState 的脏状态：先落盘防抖中的 live 文本，
        // 否则刚打完字立刻关闭会漏掉「有未保存更改」的提示。
        self.flush_all_live_shadows(cx);
        let pos = self.open_files.iter().position(|f| f.id.as_ref() == id);
        if let Some(index) = pos {
            // 保存进行中：不允许关闭，否则保存结束前的额外编辑可能丢失；
            // 保存完成（或失败）后标签页会保持打开，用户可再次关闭。
            if self.open_files[index].saving {
                return;
            }
            // 有未保存更改时先弹出确认框，避免误关丢数据。
            if self.file_is_dirty(&self.open_files[index], cx)
                && !self.open_files[index].close_prompt_pending
            {
                // 已有其它标签页的确认框在弹出：确认弹窗不可叠加，
                // 本次不弹、也不关闭，等用户处理完当前弹窗后再试。
                if self.any_prompt_pending() {
                    return;
                }
                let label = self.open_files[index].label.clone();
                self.open_files[index].close_prompt_pending = true;
                cx.notify();
                let weak = cx.entity().downgrade();
                let tab_id = id.to_string();
                let receiver = window.prompt(
                    gpui::PromptLevel::Warning,
                    &format!("“{label}”有未保存的更改"),
                    Some("关闭前是否保存？"),
                    &["保存", "不保存", "取消"],
                    cx,
                );
                cx.spawn(async move |_, cx| {
                    let answer = receiver.await.unwrap_or(2);
                    let _ = weak
                        .update(cx, |this, cx| {
                            if let Some(file) =
                                this.open_files.iter_mut().find(|f| f.id.as_ref() == tab_id)
                            {
                                file.close_prompt_pending = false;
                            }
                            match answer {
                                // 保存成功后由 save_file_by_id 的 close_after_save 关闭；
                                // 保存失败则保持打开并提示错误。
                                0 => this.save_file_by_id(&tab_id, cx, true),
                                1 => this.close_file_direct(&tab_id, cx),
                                _ => {
                                    cx.notify();
                                }
                            }
                        })
                        .ok();
                })
                .detach();
                return;
            }
            self.close_file_direct(id, cx);
        }
    }

    /// 直接关闭标签页（不做未保存确认）。
    ///
    /// 仅在以下场景使用：
    /// - 已通过 close_file 的弹窗确认；
    /// - 文件加载失败后关闭（加载失败的文件保持 disabled，不可能有未保存内容）。
    pub(super) fn close_file_direct(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.preview_file_id.as_deref() == Some(id) {
            self.preview_file_id = None;
        }
        self.loading_gens.remove(id);
        self.pending_jumps.remove(id);
        self.pending_anchors.remove(id);
        self.pending_lsp_jumps.remove(id);
        self.editor_state_subscriptions.remove(id);
        let pos = self.open_files.iter().position(|f| f.id.as_ref() == id);
        if let Some(index) = pos {
            // 关闭的是当前 tab：先收起它的补全菜单，否则 `CompletionState`
            // 会保留一个指向已移除 InputState 的可见状态。
            if self.active_file_id.as_deref() == Some(id)
                && self.open_files[index].log().is_none()
                && self.open_files[index].problems().is_none()
            {
                let editor = self.open_files[index].editor_state.clone();
                self.completion.hide_in(&editor, cx);
            }
            // LSP：发 didClose 并停掉该 tab 的同步/监听任务。
            // `close()` 内部会 take 掉任务，Drop 时不会再重复发一次。
            if let Some(session) = self.open_files[index].lsp.as_mut() {
                session.close();
            }
            let path = self.open_files[index].path.clone();
            let is_remote = self.open_files[index].ssh_config.is_some();
            let is_virtual = self.open_files[index].log().is_some()
                || self.open_files[index].problems().is_some();
            // 同一路径可能同时打开预览/编辑两个 tab：
            // 仅当这是最后一个引用该路径的 tab 时才取消文件监听并清理内容缓存。
            // 日志/问题标签没有磁盘路径，不碰 watcher / 远端缓存。
            let has_other_tab = self
                .open_files
                .iter()
                .find(|f| f.path == path && f.id.as_ref() != id)
                .is_some();
            if !is_virtual && !has_other_tab {
                // 文件关闭后同步清理 RemoteFileTreeCache 中的内容缓存，避免重新打开时看到旧内容
                if is_remote {
                    // 关键防御：用 let-else 替代 unwrap，状态不一致时跳过缓存清理，
                    // 文件关闭流程本身不受影响。
                    let Some(ssh_config) = self
                        .open_files
                        .get(index)
                        .and_then(|f| f.ssh_config.as_ref())
                    else {
                        return;
                    };
                    crate::file_manager::file_tree_cache::RemoteFileTreeCache::global()
                        .lock()
                        .remove_file(ssh_config, std::path::Path::new(&path));
                    Self::unwatch_remote_file(Path::new(&path), ssh_config, cx);
                } else {
                    Self::unwatch_file(Path::new(&path), cx);
                }
            }
            self.open_files.remove(index);
            self.tab_bar.update(cx, |tab_bar, cx| {
                tab_bar.remove_tab(id, cx);
            });
            self.refresh_problems_view(cx);

            let was_active = self.active_file_id.as_ref().map(|s| s.as_ref()) == Some(id);
            if was_active {
                self.stop_goto_link_probe();
                let next_id = if index < self.open_files.len() {
                    Some(self.open_files[index].id.clone())
                } else if !self.open_files.is_empty() {
                    Some(self.open_files[self.open_files.len() - 1].id.clone())
                } else {
                    None
                };
                if let Some(next) = next_id {
                    self.switch_to_file(&next, cx);
                } else {
                    self.active_file_id = None;
                }
            }
            // 最后一个文件关闭：编辑器收起（宽度动画到 0）
            if self.open_files.is_empty() {
                self.begin_close_animation();
            }
        }
        cx.notify();
    }

    /// 外部重命名后同步已打开的标签（文件树发起的重命名）。
    ///
    /// `from` 可能是目录：其下所有已打开的后代都要跟着改路径，否则保存时会
    /// 把内容写回旧路径、把刚删掉的旧文件又「复活」出来。
    pub fn rename_open_path(
        &mut self,
        from: &Path,
        to: &Path,
        ssh_config: Option<&SshConnectionConfig>,
        cx: &mut Context<Self>,
    ) {
        let mut renamed = 0usize;
        for file in &mut self.open_files {
            // 日志/问题标签没有磁盘路径，不跟随文件重命名。
            if file.log().is_some() || file.problems().is_some() {
                continue;
            }
            // 后端必须匹配：两台主机上可能有同名路径的文件。
            if file.ssh_config.as_ref() != ssh_config {
                continue;
            }
            let Some(new_path) = rekey_open_path(Path::new(&file.path), from, to) else {
                continue;
            };
            file.path = new_path.to_string_lossy().to_string();
            file.label = new_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| file.path.clone());
            let id = file.id.to_string();
            let label = file.label.clone();
            self.tab_bar.update(cx, |tab_bar, cx| {
                tab_bar.modify_tab(&id, |tab| tab.label = label.clone().into(), cx);
            });
            renamed += 1;
        }
        if renamed > 0 {
            self.refresh_problems_view(cx);
            log::info!("重命名后同步了 {renamed} 个已打开的标签");
            cx.notify();
        }
    }

    /// 外部删除后关闭对应的干净标签；有未保存修改的标签继续保留内存内容。
    ///
    /// 保留脏标签是最后一份未落盘数据的防丢保护。用户仍可另存或保存以重建文件，
    /// 不能因为磁盘条目被删除就静默丢弃编辑。
    pub fn close_open_path(
        &mut self,
        removed: &Path,
        ssh_config: Option<&SshConnectionConfig>,
        cx: &mut Context<Self>,
    ) {
        // live Markdown 的修改可能还在防抖后的影子 InputState 中，先同步再判断脏状态。
        self.flush_all_live_shadows(cx);
        let ids: Vec<String> = self
            .open_files
            .iter()
            .filter(|f| {
                f.log().is_none()
                    && f.problems().is_none()
                    && f.ssh_config.as_ref() == ssh_config
                    && path_is_under(Path::new(&f.path), removed)
                    && !self.file_is_dirty(f, cx)
            })
            .map(|f| f.id.to_string())
            .collect();
        for id in ids {
            self.close_file_direct(&id, cx);
        }
    }

    pub(super) fn close_other_tabs(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .open_files
            .iter()
            .filter(|f| f.id.as_ref() != id)
            .map(|f| f.id.to_string())
            .collect();
        for file_id in ids {
            self.close_file(&file_id, window, cx);
        }
    }

    pub(super) fn close_right_tabs(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.open_files.iter().position(|f| f.id.as_ref() == id);
        if let Some(index) = pos {
            let ids: Vec<String> = self.open_files[index + 1..]
                .iter()
                .map(|f| f.id.to_string())
                .collect();
            for file_id in ids {
                self.close_file(&file_id, window, cx);
            }
        }
    }

    pub(super) fn close_left_tabs(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let pos = self.open_files.iter().position(|f| f.id.as_ref() == id);
        if let Some(index) = pos {
            let ids: Vec<String> = self.open_files[..index]
                .iter()
                .map(|f| f.id.to_string())
                .collect();
            for file_id in ids {
                self.close_file(&file_id, window, cx);
            }
        }
    }

    pub(super) fn close_all_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.open_files.iter().map(|f| f.id.to_string()).collect();
        for file_id in ids {
            self.close_file(&file_id, window, cx);
        }
    }

    pub(super) fn handle_tab_reorder(
        &mut self,
        dragged_tab: DraggedTab,
        to_index: usize,
        cx: &mut Context<Self>,
    ) {
        let dragged_id = dragged_tab.tab_id.as_ref();
        let from_index = self
            .open_files
            .iter()
            .position(|f| f.id.as_ref() == dragged_id);
        if let Some(from) = from_index
            && from != to_index
        {
            let file = self.open_files.remove(from);
            let insert_idx = if to_index > from {
                to_index.saturating_sub(1)
            } else {
                to_index
            };
            let capped = insert_idx.min(self.open_files.len());
            self.open_files.insert(capped, file);
            cx.notify();
        }
    }

}

/// 文件换行风格：保存时按文件的原始风格还原，避免 CRLF 文件被改写成 LF（或反之）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineEnding {
    Unix,
    Windows,
}

impl LineEnding {
    /// 检测文本的换行风格：只看前 1000 字符内第一个换行符（与 Zed 一致）。
    pub(crate) fn detect(text: &str) -> Self {
        let mut max_ix = std::cmp::min(text.len(), 1000);
        while !text.is_char_boundary(max_ix) {
            max_ix -= 1;
        }

        if let Some(ix) = text[..max_ix].find('\n') {
            if ix > 0 && text.as_bytes()[ix - 1] == b'\r' {
                Self::Windows
            } else {
                Self::Unix
            }
        } else {
            #[cfg(windows)]
            {
                Self::Windows
            }
            #[cfg(not(windows))]
            {
                Self::Unix
            }
        }
    }
}

// 文件读写、大小/二进制安全检查与零分配行尾比较已拆分至 `crate::editor::file_io`。

/// 保存前的换行统一与还原：
/// 先把编辑器中可能混用的 `\r\n` 统一为 `\n`，再按文件原始风格还原，
/// 避免把 `\r\n` 直接 `.replace('\n', "\r\n")` 变成 `\r\r\n`。
pub(crate) fn normalize_line_endings(text: &str, line_ending: LineEnding) -> String {
    let unified = text.replace("\r\n", "\n");
    match line_ending {
        LineEnding::Unix => unified,
        LineEnding::Windows => unified.replace('\n', "\r\n"),
    }
}

pub(super) struct RemoteSaveConflict {
    /// `None` = 远端已删除或变成二进制，无法提供可重新加载的文本。
    remote_text: Option<String>,
    remote_encoding: FileEncoding,
    remote_stamp: Option<crate::ssh::sftp_fs::RemoteFileStamp>,
    deleted: bool,
}

pub(super) enum SaveAttemptOutcome {
    Saved {
        written: String,
        remote_stamp: Option<crate::ssh::sftp_fs::RemoteFileStamp>,
    },
    Conflict(RemoteSaveConflict),
    Failed(String),
}

/// 保存远端文件前做乐观并发检查：`expected` 与当前 metadata 不一致时，
/// 再读一次远端内容确认是否真的被外部改过（仅 touch 改 mtime 不算冲突）。
pub(super) fn check_remote_save_conflict(
    config: &SshConnectionConfig,
    path: &str,
    original: &str,
    is_live: bool,
    expected: Option<&crate::ssh::sftp_fs::RemoteFileStamp>,
) -> Result<Option<RemoteSaveConflict>, String> {
    let meta = match crate::ssh::sftp_fs::metadata(config, path) {
        Ok(meta) => meta,
        Err(meta_err) => {
            // 文件被删除时 SFTP metadata 会失败；用 exists 区分“删了”和其他网络错误。
            match crate::ssh::sftp_fs::exists(config, path) {
                Ok(false) => {
                    return Ok(Some(RemoteSaveConflict {
                        remote_text: None,
                        remote_encoding: FileEncoding::Utf8,
                        remote_stamp: None,
                        deleted: true,
                    }));
                }
                _ => return Err(format!("检查远端文件状态失败: {meta_err}")),
            }
        }
    };
    let current = crate::ssh::sftp_fs::RemoteFileStamp::from(&meta);
    if expected == Some(&current) {
        return Ok(None);
    }
    // `expected` 为 None 表示打开路径没有记录到快照（缓存命中秒开、手动重载
    // 等），此时不能直接跳过检查，而是读取远端内容与本地基线比对：内容一致
    // 就当作无外部修改，不一致则走冲突确认。
    let bytes = crate::ssh::sftp_fs::read_file_bytes(config, path)
        .map_err(|e| format!("读取远端文件以确认冲突失败: {e}"))?
        .unwrap_or_default();
    if crate::ssh::sftp_fs::is_binary_bytes(&bytes) {
        return Ok(Some(RemoteSaveConflict {
            remote_text: None,
            remote_encoding: FileEncoding::Utf8,
            remote_stamp: Some(current),
            deleted: false,
        }));
    }
    let decoded = crate::editor::encoding::decode_bytes(&bytes);
    if content_matches_baseline(&decoded.text, original, is_live) {
        return Ok(None);
    }
    Ok(Some(RemoteSaveConflict {
        remote_text: Some(decoded.text),
        remote_encoding: decoded.encoding,
        remote_stamp: Some(current),
        deleted: false,
    }))
}

/// 将文本写入本地或远程文件，返回实际写入的内容（用于更新磁盘基线）。
///
/// - 本地：创建缺失的父目录后直接覆盖写入（与 Zed 的 LocalFs::save 一致，
///   保留已存在 inode 的权限位）。
/// - 远程：通过 SFTP 按原始字节覆盖写入（复用连接缓存，失败自动重连一次）。
/// - 按文件原编码写回；若文本含该编码无法表示的字符则报错（阻止保存），
///   避免静默替换为 `?` 破坏内容。
pub(crate) fn save_text_to_file(
    path: &str,
    ssh_config: Option<&SshConnectionConfig>,
    original: &str,
    text: &str,
    encoding: FileEncoding,
) -> Result<String, String> {
    let line_ending = LineEnding::detect(original);
    let output = normalize_line_endings(text, line_ending);

    let (bytes, had_errors) = encoding::encode_text(&output, encoding);
    if had_errors {
        return Err(format!(
            "文件为 {} 编码，内容包含该编码无法表示的字符（如 emoji 或特殊符号）。\n可将文件编码转换为 UTF-8 后重试。",
            encoding.label()
        ));
    }

    if let Some(config) = ssh_config {
        crate::ssh::sftp_fs::write_file_bytes_atomic(config, path, &bytes)
            .map_err(|e| format!("写入远程文件失败: {e}"))?;
    } else {
        atomic_write_local(Path::new(path), &bytes)
            .map_err(|e| format!("写入本地文件失败: {e}"))?;
    }
    Ok(output)
}

/// 原子写本地文件：先写同目录临时文件再 rename，保证崩溃时不产生半截文件。
pub(super) fn atomic_write_local(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }

    #[cfg(unix)]
    let orig_mode = std::fs::metadata(path)
        .ok()
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()));

    let tmp = {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
        let mut p = path.to_path_buf();
        p.set_file_name(format!(".{file_name}.tmp.{pid}-{nanos}"));
        p
    };

    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        if let Some(mode) = orig_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(mode));
        }
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Some(dir) = parent
        && let Ok(f) = std::fs::File::open(dir)
    {
        let _ = f.sync_all();
    }
    Ok(())
}

/// 判断 `prepareRename` 的错误是否属于「服务器明确拒绝重命名」。
///
/// LSP 规范没有为「不可重命名」定义专用错误码，实践中服务器回
/// `InvalidParams`(-32602)，消息形如 "No references found at position"
/// （rust-analyzer 实测）。
///
/// 与「传输/超时失败」区分开很重要：前者应直接告诉用户不可重命名，
/// 后者才该退回按词边界猜的老行为。混为一谈会让用户在关键字上看到输入框、
/// 输完却没有任何效果。
pub(crate) fn is_rename_rejection(err: &anyhow::Error) -> bool {
    let msg = format!("{err}");
    // 明确的语义拒绝。
    msg.contains("No references found")
        || msg.contains("cannot be renamed")
        || msg.contains("not renameable")
        || msg.contains("InvalidParams")
        || msg.contains("-32602")
}

