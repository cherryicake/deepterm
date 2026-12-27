//! LSP 语义交互与服务器生命周期操作子模块。
//!
//! 包含跳转定义/类型/实现、查找引用、文档格式化、补全导航、悬浮提示、
//! 符号重命名、签名帮助、Code Action、Inlay Hints、Problems 面板聚合、
//! LSP 日志标签页以及服务器启停/重启等方法。
//!
//! 通过 `#[path = "lsp_ops.rs"] mod lsp_ops;` 挂载在 `editor.rs` 下。

use super::*;

impl Editor {
    /// 重命名：光标处符号改名，应用服务器返回的整个 `WorkspaceEdit`。
    ///
    /// `Editor` 里有会话（uri + client），而命名面板只有编辑器实体，
    /// 所以由面板回调到这里发起请求。
    ///
    /// 跨文件是常态（rust-analyzer 改结构体字段会同时改所有使用点）。
    /// 已打开的标签走编辑事务（保留撤销历史并自动发 didChange），未打开
    /// 的文件在后台读改写回磁盘，保留各自的编码与换行风格。
    pub(crate) fn apply_rename(
        &mut self,
        editor: &Entity<InputState>,
        position: lsp_types::Position,
        new_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some((client, origin_uri)) = self
            .active_lsp_client(cx)
            .zip(self.active_lsp_session().map(|s| s.uri().clone()))
        else {
            return;
        };
        // 请求期间用户可能切标签/切主机；后续编辑必须按发起时的归属处理。
        let ssh = self
            .active_lsp_session()
            .and_then(|s| s.ssh_config().cloned());
        let editor = editor.clone();
        cx.spawn(async move |this, cx| {
            let Ok(Some(edit)) = client.rename(&origin_uri, position, &new_name).await else {
                return;
            };

            if let Some(lsp_types::DocumentChanges::Operations(ops)) = &edit.document_changes {
                let has_resource_ops = ops.iter().any(|op| {
                    matches!(op, lsp_types::DocumentChangeOperation::Op(_))
                });
                if has_resource_ops {
                    // 文件创建/移动/删除无法用 TextEdit 表达，当前只应用文本
                    // 编辑。明确记日志，避免用户以为重命名“什么都没做”。
                    log::warn!("lsp: rename contains file resource operations; text edits only");
                }
            }

            let uris = crate::editor::lsp::features::affected_uris(&edit);
            let mut disk_jobs: Vec<(
                std::path::PathBuf,
                String,
                Option<crate::ssh::SshConnectionConfig>,
                Vec<lsp_types::TextEdit>,
            )> = Vec::new();
            let mut open_files = 0usize;

            let Some(entity) = this.upgrade() else {
                return;
            };
            entity.update(cx, |this, cx| {
                for uri in uris {
                    let Some(edits) = crate::editor::lsp::features::edits_for_uri(&edit, &uri) else {
                        continue;
                    };
                    if edits.is_empty() {
                        continue;
                    }
                    // 发起请求的那个编辑器即使标签已被关闭，也还能安全应用
                    // 编辑（InputState 实体仍然存活）。
                    if crate::editor::lsp::client::uri_eq(&uri, &origin_uri) {
                        editor.update(cx, |state, cx| {
                            crate::editor::lsp::session::apply_text_edits(state, edits, cx);
                        });
                        open_files += 1;
                        continue;
                    }
                    let Some(path) = crate::editor::lsp::client::uri_to_path(&uri) else {
                        log::warn!("lsp: rename target is not a file uri: {uri}");
                        continue;
                    };
                    let path_str = path.to_string_lossy().to_string();
                    if let Some(tab_id) = this.find_open_tab_by_path(&path_str, ssh.as_ref()) {
                        let Some(file) = this.open_files.iter().find(|f| f.id.as_ref() == tab_id)
                        else {
                            continue;
                        };
                        if file.read_only {
                            log::warn!("lsp: skip read-only rename target {path_str}");
                            continue;
                        }
                        let state = file.editor_state.clone();
                        state.update(cx, |state, cx| {
                            crate::editor::lsp::session::apply_text_edits(state, edits, cx);
                        });
                        open_files += 1;
                    } else {
                        disk_jobs.push((path, path_str, ssh.clone(), edits));
                    }
                }
            });

            // 未打开的文件：后台读取 → 应用编辑 → 原子写回。远端文件也走
            // 同一条路径，服务器和文件在同一台主机上。
            let (disk_applied, disk_failed) = if disk_jobs.is_empty() {
                (0usize, 0usize)
            } else {
                cx.background_spawn(async move {
                    let mut applied = 0usize;
                    let mut failed = 0usize;
                    for (path, path_str, ssh, edits) in disk_jobs {
                        let loaded = match ssh.as_ref() {
                            Some(config) => load_remote_text(config, &path_str),
                            None => load_local_text(&path),
                        };
                        let loaded = match loaded {
                            Ok(loaded) => loaded,
                            Err(e) => {
                                log::warn!("lsp: rename read failed for {path_str}: {e}");
                                failed += 1;
                                continue;
                            }
                        };
                        if loaded.read_only {
                            log::warn!("lsp: skip read-only rename target {path_str}");
                            failed += 1;
                            continue;
                        }
                        let rope = ropey::Rope::from(loaded.text.as_str());
                        let byte_edits =
                            crate::editor::lsp::features::to_byte_edits(&rope, edits);
                        let new_text =
                            crate::editor::lsp::features::apply_byte_edits(&loaded.text, &byte_edits);
                        if new_text == loaded.text {
                            applied += 1;
                            continue;
                        }
                        match save_text_to_file(
                            &path_str,
                            ssh.as_ref(),
                            &loaded.text,
                            &new_text,
                            loaded.encoding,
                        ) {
                            Ok(_) => applied += 1,
                            Err(e) => {
                                log::warn!("lsp: rename write failed for {path_str}: {e}");
                                failed += 1;
                            }
                        }
                    }
                    (applied, failed)
                })
                .await
            };

            log::info!(
                "lsp: rename applied to {open_files} open file(s), {disk_applied} unopened file(s), {disk_failed} failed"
            );
            if disk_failed > 0
                && let Some(entity) = this.upgrade()
            {
                entity.update(cx, |this, cx| {
                    this.show_notification(
                        format!("重命名有 {disk_failed} 个文件写入失败，详见 LSP 日志"),
                        NotificationKind::Warning,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// LSP 请求的三件套：编辑器实体、客户端、文件 URI。缺任一即无 LSP。
    pub(super) fn lsp_context(
        &self,
        cx: &App,
    ) -> Option<(
        Entity<InputState>,
        std::sync::Arc<crate::editor::lsp::client::LspClient>,
        lsp_types::Url,
    )> {
        let editor = self.active_text_editor(cx)?;
        let uri = self.active_lsp_session()?.uri().clone();
        let client = self.active_lsp_client(cx)?;
        Some((editor, client, uri))
    }

    /// 跳转定义：跳到服务器给的第一个位置（**支持跨文件**）。
    ///
    /// 对照 Zed 的 `go_to_definition_of_kind`：它拿到 `Location` 后
    /// `open_local_buffer_via_lsp` 打开目标文件再选中区间——从不因为
    /// 「目标在别的文件」而放弃。
    ///
    /// 之前的实现只在目标 uri 与当前文件相同时才跳，跨文件时静默返回，
    /// 于是「跳转不工作」——而这恰恰是最常见的场景（跳到其它模块的定义）。
    pub(super) fn goto_definition(&mut self, _: &GotoDefinition, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_kind(LspGotoKind::Definition, window, cx);
    }

    /// 跳转声明（`textDocument/declaration`）。
    pub(super) fn goto_declaration(
        &mut self,
        _: &GotoDeclaration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.goto_kind(LspGotoKind::Declaration, window, cx);
    }

    /// 跳转类型定义（`textDocument/typeDefinition`）。
    pub(super) fn goto_type_definition(
        &mut self,
        _: &GotoTypeDefinition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.goto_kind(LspGotoKind::TypeDefinition, window, cx);
    }

    /// 跳转实现（`textDocument/implementation`）。
    pub(super) fn goto_implementation(
        &mut self,
        _: &GotoImplementation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.goto_kind(LspGotoKind::Implementation, window, cx);
    }

    /// 跳转族的公共实现：四个动作只有请求方法不同。
    pub(super) fn goto_kind(&mut self, kind: LspGotoKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, client, uri)) = self.lsp_context(cx) else {
            return;
        };
        let position = editor.read(cx).lsp_cursor_position();
        // 归属在发请求**之前**捕获：响应到达时用户可能已经切了标签。
        let origin = self.lsp_jump_origin();
        // 跳转前记录「从哪来」，供 `ctrl--` 返回。
        self.push_nav_history(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = match kind {
                LspGotoKind::Definition => client.goto_definition(&uri, position).await,
                LspGotoKind::Declaration => client.goto_declaration(&uri, position).await,
                LspGotoKind::TypeDefinition => client.goto_type_definition(&uri, position).await,
                LspGotoKind::Implementation => client.goto_implementation(&uri, position).await,
            };
            let Ok(Some(response)) = result else {
                return;
            };
            let Some(location) = crate::editor::lsp::features::first_location(&response) else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.open_lsp_location(&location, origin, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// 停止当前跳转链接探测并让在飞响应作废（不碰 InputState 的下划线状态）。
    pub(super) fn stop_goto_link_probe(&mut self) {
        self.goto_link_probe = None;
        self.goto_link_probe_task = None;
        self.goto_link_probe_generation = self.goto_link_probe_generation.wrapping_add(1);
    }

    /// 更新 Cmd/Ctrl 悬停下的跳转链接下划线范围。
    ///
    /// 不再仅凭「指针下是个词」就画下划线：先以词起点向 LSP 发
    /// `textDocument/definition`（80ms 防抖、同词复用），只有服务器真的返回
    /// 可跳转目标时才写入 `InputState`，由 `TextElement` 画实线下划线与手型
    /// 指针。注释、字符串、关键字等跳转无结果的位置不会出现标记。
    pub(super) fn update_goto_link_highlight(
        &mut self,
        position: Option<gpui::Point<Pixels>>,
        secondary: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.active_text_editor(cx) else {
            self.stop_goto_link_probe();
            return;
        };

        let candidate = if secondary {
            let client = self
                .active_lsp_client(cx)
                .filter(|client| client.supports_definition());
            let uri = self
                .active_lsp_session()
                .map(|session| session.uri().clone());
            match (client, uri) {
                (Some(client), Some(uri)) => position.and_then(|position| {
                    let state = editor.read(cx);
                    if !state.click_is_in_text(position)
                        || state.hover_popover_contains(position)
                        || state.hover_keyboard_takeover()
                    {
                        return None;
                    }
                    let offset = state.hover_offset_for_mouse(position)?;
                    let range = state.text.word_range(offset)?;
                    let probe_offset = range.start;
                    let text_version = state.text_version;
                    let lsp_position = crate::editor::lsp::features::offset_to_position(
                        state.text(),
                        probe_offset,
                    );
                    let key = GotoLinkProbeKey {
                        editor_id: editor.entity_id(),
                        uri: uri.clone(),
                        range: range.clone(),
                        offset: probe_offset,
                        text_version,
                    };
                    Some((key, range, lsp_position, client, uri))
                }),
                _ => None,
            }
        } else {
            None
        };

        let Some((key, range, lsp_position, client, uri)) = candidate else {
            self.clear_goto_link_highlight(cx);
            return;
        };

        // 同一词上移动：复用已有探测结果（已通过 → 保持/恢复下划线；
        // 等待中或已确认不可跳转 → 保持清除，不重复发请求）。
        if let Some(probe) = self.goto_link_probe.as_ref()
            && probe.key == key
        {
            let range = if probe.verified { Some(range) } else { None };
            editor.update(cx, |state, cx| state.set_goto_link_range(range, cx));
            return;
        }

        // 新目标：先清掉旧下划线与旧探测，等 LSP 验证通过再显示。
        self.stop_goto_link_probe();
        self.goto_link_probe = Some(GotoLinkProbeState {
            key: key.clone(),
            verified: false,
        });
        editor.update(cx, |state, cx| state.set_goto_link_range(None, cx));

        self.goto_link_probe_generation = self.goto_link_probe_generation.wrapping_add(1);
        let generation = self.goto_link_probe_generation;
        let probe_editor = editor.downgrade();
        let probe_range = range;
        let text_version = key.text_version;
        self.goto_link_probe_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(GOTO_LINK_PROBE_DELAY_MS))
                .await;
            let still_current = this
                .update(cx, |this, _cx| {
                    this.goto_link_probe_generation == generation
                        && this
                            .goto_link_probe
                            .as_ref()
                            .is_some_and(|probe| probe.key == key)
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let has_location = client
                .goto_definition(&uri, lsp_position)
                .await
                .ok()
                .flatten()
                .and_then(|response| crate::editor::lsp::features::first_location(&response))
                .is_some();
            this.update(cx, |this, cx| {
                if this.goto_link_probe_generation != generation {
                    return;
                }
                let Some(probe) = this.goto_link_probe.as_mut() else {
                    return;
                };
                if probe.key != key {
                    return;
                }
                probe.verified = has_location;
                if has_location {
                    let _ = probe_editor.update(cx, |state, cx| {
                        if state.text_version == text_version {
                            state.set_goto_link_range(Some(probe_range), cx);
                        }
                    });
                }
            })
            .ok();
        }));
    }

    pub(super) fn clear_goto_link_highlight(&mut self, cx: &mut Context<Self>) {
        self.stop_goto_link_probe();
        if let Some(editor) = self.active_text_editor(cx) {
            editor.update(cx, |state, cx| state.set_goto_link_range(None, cx));
        }
    }

    /// 进入 Cmd/Ctrl 跳转模式时收起/quiesce 普通 LSP hover 卡片。
    ///
    /// 与 VSCode / Winc 的链接手势一致：修饰键按住期间用户是在选跳转目标，
    /// 此时再弹注解卡既干扰下划线，也可能在停顿时截走点击。
    pub(super) fn suppress_hover_for_goto(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        if editor.read(cx).hover_popover().is_some() {
            self.hover.hide_in(&editor, cx);
            cx.notify();
        } else {
            self.hover.cancel_request(&editor, cx);
        }
    }

    /// Cmd+Click（其余平台 Ctrl+Click）跳到点击处的定义——和 VSCode 一样。
    ///
    /// 事件顺序天然对齐 VSCode：更深一层的输入框先收到这次按下，并把光标
    /// 移到点击位置（VSCode `gotoDefinition()` 的第一行也正是
    /// `this.editor.setPosition(position)`），我们随后按**当前光标**发请求
    /// （它的 `goToCommands` 读的同样是 `editor.getPosition()`）。所以这里
    /// 不必自己换算偏移，只需要判定与转发。
    pub(super) fn goto_definition_at_click(
        &mut self,
        event: &gpui::MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !is_goto_definition_click(event) {
            return;
        }
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        // 必须点在正文上：行号栏、git 色条、折叠箭头各自有点击语义。
        // 对照 VSCode 的 `target.type === MouseTargetType.CONTENT_TEXT`。
        if !editor.read(cx).click_is_in_text(event.position) {
            return;
        }
        self.stop_goto_link_probe();
        editor.update(cx, |state, cx| state.set_goto_link_range(None, cx));
        self.goto_kind(LspGotoKind::Definition, window, cx);
    }

    /// 打开一个 LSP `Location`：同文件直接选中，跨文件先开目标文件再跳。
    ///
    /// LSP 的位置是 (line, character)（UTF-16 列，0 基）；编辑器内部的
    /// `jump_to_line_col` 收 1 基行号，所以这里 +1。
    /// 压入一条跳转历史（跳转**前**调用）。
    ///
    /// 记录当前文件与光标偏移，供 [`Self::navigate_back`] 返回。
    pub(super) fn push_nav_history(&mut self, cx: &App) {
        let Some(tab_id) = self.active_file_id.as_ref() else {
            return;
        };
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let offset = editor.read(cx).cursor();
        let entry = NavLocation {
            tab_id: tab_id.to_string(),
            offset,
        };
        // 连续在同一点跳转不重复压栈（避免历史里一堆相同项）。
        if self.nav_history.last() == Some(&entry) {
            return;
        }
        self.nav_history.push(entry);
        if self.nav_history.len() > NAV_HISTORY_LIMIT {
            self.nav_history.remove(0);
        }
    }

    /// 返回上一个跳转位置（`ctrl--`）。
    ///
    /// 对照 Zed 的 `navigate_backward`：弹出栈顶并跳回去。栈空时什么都不做
    /// （不报错——用户连按几次到底了是正常操作）。
    pub(super) fn navigate_back(&mut self, _: &NavigateBack, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.nav_history.pop() else {
            log::debug!("lsp: navigation history is empty");
            return;
        };
        // 目标标签可能已被关闭：继续往回找，直到找到一个还存在的。
        let mut target = target;
        loop {
            let exists = self
                .open_files
                .iter()
                .any(|f| f.id.as_ref() == target.tab_id);
            if exists {
                break;
            }
            match self.nav_history.pop() {
                Some(next) => target = next,
                None => return,
            }
        }

        // 切到那个标签并把光标放回原偏移。
        let tab_id = target.tab_id.clone();
        self.switch_to_file(&tab_id, cx);
        let editor = self
            .open_files
            .iter()
            .find(|f| f.id.as_ref() == tab_id)
            .map(|f| f.editor_state.clone());
        if let Some(editor) = editor {
            editor.update(cx, |state, cx| {
                let offset = target.offset.min(state.text().len());
                state.selected_range = (offset..offset).into();
                state.reveal_offset(offset, cx);
                cx.notify();
            });
        }
        let _ = window;
        cx.notify();
    }

    /// 捕获当前会话的跳转归属（必须在发请求**之前**调，理由见 [`LspJumpOrigin`]）。
    pub(super) fn lsp_jump_origin(&self) -> Option<LspJumpOrigin> {
        let tab_id = self.active_file_id.clone();
        self.active_lsp_session().map(|s| LspJumpOrigin {
            uri: s.uri().clone(),
            ssh_config: s.ssh_config().cloned(),
            root: s.server_root().map(|r| r.to_path_buf()),
            tab_id,
        })
    }

    /// 打开一个 LSP `Location`：同文件直接选中，跨文件先开目标文件再跳。
    pub(super) fn open_lsp_location(
        &mut self,
        location: &lsp_types::Location,
        origin: Option<LspJumpOrigin>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 目标就是当前文件：直接跳，避免多余的「打开」往返。
        //
        // 必须走 `uri_eq` 而不是 `==`：windows 上 rust-analyzer 回的盘符
        // 小写（`/c:/...`）而我们存的是大写（`/C:/...`），精确比较会把
        // 同文件跳转误判成跨文件 → 每次跳转都新开标签而非原地移光标。
        //
        // 归属（uri + 主机）用**发起请求时**捕获的 `origin`；事后重问
        // `active_lsp_session()` 在用户切过标签后会拿到错的会话。没捕获到的
        // 调用方（测试里的直接跳转）退回当前会话，行为与改动前一致。
        let active = origin.or_else(|| self.lsp_jump_origin());
        let same_file = active
            .as_ref()
            .map(|o| crate::editor::lsp::client::uri_eq(&o.uri, &location.uri))
            .unwrap_or(false);

        match lsp_location_action(location, same_file) {
            // 非 file:// uri（如 untitled:）：无法打开，保持不动作。
            LspJumpAction::Ignore => {
                log::debug!("lsp: cannot open non-file location {}", location.uri);
            }
            LspJumpAction::JumpInPlace { position } => {
                // 跳到**发起请求的那个标签**，不是此刻活动的标签。
                //
                // `same_file` 是用请求前捕获的 `origin` 算的，用户在这段
                // 等待里切了标签时，两者会指向不同文件：按活动标签跳会把
                // 光标打进一个毫不相干的文件。发起标签已关闭时才退回活动
                // 标签（此时没有更好的落点）。
                let tab_id = active
                    .as_ref()
                    .and_then(|o| o.tab_id.clone())
                    .filter(|id| self.open_files.iter().any(|f| &f.id == id))
                    .or_else(|| self.active_file_id.clone());
                if let Some(tab_id) = tab_id {
                    self.jump_to_lsp_position(&tab_id, position, window, cx);
                }
            }
            // 跨文件（或目标未打开）：打开并定位。
            //
            // **按当前会话的归属决定走哪条打开路径**：远端会话（服务器跑在
            // SSH 那台机器上）返回的 Location 路径也在那台机器上，必须走
            // 远程打开；按本地路径打开会去本机磁盘上找一个不存在的文件，
            // 结果是「跳转了但什么也没发生」。
            LspJumpAction::OpenFile { path, position } => {
                // 归属拆成两半：主机决定走哪条打开路径，根决定目标文件接哪个服务器。
                let (remote, origin_root) = match active {
                    Some(o) => (o.ssh_config, o.root),
                    None => (None, None),
                };
                let path_str = path.to_string_lossy().to_string();
                if let Some(root) = origin_root {
                    // 记下「这个文件是这台服务器报出来的」。`start_lsp_for_tab`
                    // 打开它时直接挂回这个根，不再按落点路径另算一个。
                    let key = lsp_jump_root_key(&path_str, remote.as_ref());
                    self.lsp_jump_roots.insert(key.clone(), root);
                    self.prune_lsp_jump_roots(&key);
                }
                match remote.as_ref() {
                    Some(ssh_config) => self.open_remote_file_at_line_col(
                        path_str.clone(),
                        ssh_config.clone(),
                        // 行列留空：目标文本可能还在异步加载，LSP Position
                        // 必须等加载完成后按 UTF-16 换算，不能提前降级成
                        // 编译器口径的 1 基字符列。
                        None,
                        None,
                        window,
                        cx,
                    ),
                    None => self.open_file_at_line_col(path.clone(), None, None, window, cx),
                }
                // 打开动作可能是同步复用已有标签，也可能是新标签（还在
                // loading）。两种情况都交给 `jump_to_lsp_position`：它会在
                // 未加载时把 Position 放进 `pending_lsp_jumps`。
                if let Some(tab_id) = self.find_open_tab_by_path(&path_str, remote.as_ref()) {
                    self.jump_to_lsp_position(&tab_id, position, window, cx);
                } else {
                    log::debug!("lsp: target file opened but tab not found for jump: {path_str}");
                }
            }
        }
    }

    /// 查找引用：跳到第一个结果（**支持跨文件**，与跳转定义同一管线）。
    ///
    /// 完整的引用列表面板需要新的 UI；这里先保证「能跳到第一个」，
    /// 与 `goto_definition` 共用 [`Self::open_lsp_location`]。
    pub(super) fn find_references(&mut self, _: &FindReferences, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, client, uri)) = self.lsp_context(cx) else {
            return;
        };
        let position = editor.read(cx).lsp_cursor_position();
        // 归属在发请求**之前**捕获（同 `goto_kind`）。
        let origin = self.lsp_jump_origin();
        self.push_nav_history(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(locations) = client.references(&uri, position, true).await else {
                return;
            };
            let Some(first) = locations.first().cloned() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.open_lsp_location(&first, origin, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// 格式化文档：应用服务器返回的 `TextEdit[]`。
    pub(super) fn format_document(
        &mut self,
        _: &FormatDocument,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((editor, client, uri)) = self.lsp_context(cx) else {
            return;
        };
        let tab_size = editor.read(cx).tab_size;

        // 有选区时格式化**选区**（`textDocument/rangeFormatting`），
        // 无选区才格式化整篇。对照 LSP 规范：两个方法分开正是为了这个
        // 区分——此前一律调 `formatting`，用户选中几行按格式化会改掉整篇。
        let selection = {
            let state = editor.read(cx);
            let range = state.selected_range;
            if range.is_empty() {
                None
            } else {
                let text = state.text();
                Some(lsp_types::Range::new(
                    crate::editor::lsp::features::offset_to_position(text, range.start),
                    crate::editor::lsp::features::offset_to_position(text, range.end),
                ))
            }
        };

        cx.spawn(async move |_this, cx| {
            let edits = match selection {
                Some(range) => {
                    client
                        .range_formatting(
                            &uri,
                            range,
                            tab_size.tab_size as u32,
                            !tab_size.hard_tabs,
                        )
                        .await
                }
                None => {
                    client
                        .formatting(&uri, tab_size.tab_size as u32, !tab_size.hard_tabs)
                        .await
                }
            };
            let Ok(edits) = edits else {
                return;
            };
            cx.update_entity(&editor, |state, cx| {
                crate::editor::lsp::session::apply_text_edits(state, edits, cx);
            });
        })
        .detach();
    }

    /// 手动触发补全。
    pub(super) fn trigger_completion(
        &mut self,
        _: &TriggerCompletion,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let Some(uri) = self.active_lsp_session().map(|s| s.uri().clone()) else {
            // 没有可用会话：顺手收起可能残留的旧菜单。
            self.completion.hide_in(&editor, cx);
            cx.notify();
            return;
        };
        let client = self.active_lsp_client(cx);
        let pending_sync = self
            .active_lsp_session_mut()
            .and_then(|s| s.take_pending_change());
        self.completion
            .trigger(&editor, client, uri, pending_sync, cx);
        cx.notify();
    }

    /// 切换 hover 浮层的键盘接管（vim normal 下的 `K`）。
    ///
    /// 三态：
    /// 1. 没有浮层 → 按**光标位置**请求 hover（不等防抖），显示卡片；
    /// 2. 有浮层但没被接管 → 打开键盘接管，此后 `hjkl` / 方向键滚动内容，
    ///    鼠标移动与点击外部都不再收起它；
    /// 3. 已被接管 → 退出接管（浮层保留，下次按 K 可再进入）。
    ///
    /// 接管是虚拟的（见 `InputState::hover_keyboard_takeover` 的文档）：
    /// 焦点物理上还在编辑器里，只是 `hjkl` 等键被全局拦截器提前拿走。
    /// 第2步之后隐藏路径都必须先问
    /// [`InputState::hover_keyboard_takeover`] —— 对照 Zed：它在
    /// `element/mouse.rs:466`、`editor.rs:10234`、`element.rs:697` 三处用
    /// `hover_state.focused()` 做同样的守卫。
    pub(super) fn toggle_hover(&mut self, _: &Hover, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };

        // 态 3：已被接管 → 退出接管（浮层保留）。
        if editor.read(cx).hover_keyboard_takeover() {
            editor.update(cx, |state, cx| {
                state.set_hover_keyboard_takeover(false);
                cx.notify();
            });
            log::info!("lsp: hover 退出键盘接管");
            return;
        }

        // 态 2：浮层已显示 → 打开接管。
        if editor.read(cx).hover_popover().is_some() {
            editor.update(cx, |state, cx| {
                state.set_hover_keyboard_takeover(true);
                // 接管期间不允许有待执行的延迟隐藏悬着。
                state.cancel_hover_hide();
                cx.notify();
            });
            log::info!("lsp: hover 已被键盘接管，hjkl 可滚动内容");
            cx.notify();
            return;
        }

        // 态 1：请求 hover。用光标位置（而不是鼠标位置）—— 按键触发的查询
        // 关心的是「光标在哪」。
        let Some(uri) = self.active_lsp_session().map(|s| s.uri().clone()) else {
            return;
        };
        let client = self.active_lsp_client(cx);
        let cursor = editor.read(cx).cursor();
        // 普通 hover 接管浮层后，签名帮助就不能再认为自己拥有当前卡片；
        // 否则光标再动时它会把注释卡当成签名卡刷新掉。
        self.signature_help_active = false;
        self.signature_hover_anchor = None;
        self.hover
            .on_keyboard_triggered(cursor, &editor, client, uri, cx);
        cx.notify();
    }

    /// 补全菜单：下一项。
    pub(super) fn completion_next(&mut self, _: &CompletionNext, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.prepare_completion_navigation(window, cx) else {
            return;
        };
        self.completion.move_selection(1);
        self.completion.sync_selection(&editor, cx);
        cx.notify();
    }

    /// 补全菜单：上一项。
    pub(super) fn completion_prev(&mut self, _: &CompletionPrev, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.prepare_completion_navigation(window, cx) else {
            return;
        };
        self.completion.move_selection(-1);
        self.completion.sync_selection(&editor, cx);
        cx.notify();
    }

    /// 补全菜单：第一项。
    pub(super) fn completion_first(
        &mut self,
        _: &CompletionFirst,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.prepare_completion_navigation(window, cx) else {
            return;
        };
        self.completion.select_first();
        self.completion.sync_selection(&editor, cx);
        cx.notify();
    }

    /// 补全菜单：最后一项。
    pub(super) fn completion_last(&mut self, _: &CompletionLast, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.prepare_completion_navigation(window, cx) else {
            return;
        };
        self.completion.select_last();
        self.completion.sync_selection(&editor, cx);
        cx.notify();
    }

    /// 补全导航动作的可见性、焦点与过期校验。
    ///
    /// 菜单不可见或焦点不在编辑区时显式放行按键；一旦菜单当时可见，就先消费
    /// 按键，即使 `validate` 随后发现菜单过期，也不能把方向键透给编辑器。
    pub(super) fn prepare_completion_navigation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<InputState>> {
        if !self.completion.is_visible() {
            // GPUI 的动作在冒泡阶段**默认阻断**传播；补全拦截器无条件绑定在
            // `Input` 上，菜单不可见时必须显式放行，后面的 `editor::Enter` /
            // `IndentInline` / 方向键才会继续执行。
            cx.propagate();
            return None;
        }
        let Some(editor) = self.focused_completion_editor(window, cx) else {
            cx.propagate();
            return None;
        };
        cx.stop_propagation();
        self.completion.validate(&editor, cx);
        if !self.completion.is_visible() {
            return None;
        }
        Some(editor)
    }

    /// 补全菜单：确认插入。
    pub(super) fn completion_confirm(
        &mut self,
        _: &CompletionConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.completion.is_visible() {
            // GPUI 的动作在冒泡阶段**默认阻断**传播；补全拦截器无条件绑定在
            // `Input` 上，菜单不可见时必须显式放行，后面的 `editor::Enter` /
            // `IndentInline` / 方向键才会继续执行。
            cx.propagate();
            return;
        }
        log::info!(
            "lsp: completion Confirm 键位触发 anchor={}",
            self.completion.anchor()
        );
        let Some(editor) = self.focused_completion_editor(window, cx) else {
            cx.propagate();
            return;
        };
        // **先消费按键，再校验菜单**。`validate` 可能因为光标/文本/焦点已变
        // 而收起菜单；此时若还没 `stop_propagation`，Enter 会继续派发给
        // `Input` 上的 `editor::Enter`，用户看到的就是「补全没插入，反而多
        // 了一个换行」。只要菜单状态是可见，这次 Enter/Tab 就归补全管。
        cx.stop_propagation();
        // 确认菜单仍属于当前编辑器/光标；切 tab 或点走光标后不能拿旧候选
        // 往新位置插入。
        self.completion.validate(&editor, cx);
        if !self.completion.is_visible() {
            return;
        }
        let client = self.active_lsp_client(cx);
        // 需要 `completionItem/resolve` 时，在这里 spawn：只有
        // `Context<Editor>` 能把 `cx` 带进 async 块。
        let pending = self.completion.confirm(&editor, client.clone(), cx);
        if let (Some((item, range)), Some(client)) = (pending, client) {
            // resolve 是异步的；期间用户可能继续输入。文本变了以后响应里的
            // 区间/附加编辑都基于旧文档，宁可放弃这次插入，也不能写错位置。
            let text_version = editor.read(cx).text_version();
            cx.spawn(async move |_this, cx| {
                let resolved = client.resolve_completion(item.clone()).await;
                let item = match resolved {
                    Ok(item) => item,
                    // resolve 失败不该阻止补全本身：用原候选照常插入。
                    Err(e) => {
                        log::debug!("lsp: completionItem/resolve failed, using raw item: {e}");
                        item
                    }
                };
                // `apply_completion_item` 需要 `&mut App`；`AsyncApp`
                // 通过 `update` 提供。
                cx.update(|cx| {
                    if editor.read(cx).text_version() != text_version {
                        log::debug!("lsp: 文本在 resolve 期间变化，放弃本次补全");
                        return;
                    }
                    crate::editor::completion::apply_completion_item(&item, &editor, range, cx);
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// 补全菜单：取消（Esc）。
    pub(super) fn completion_cancel(
        &mut self,
        _: &CompletionCancel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.completion.is_visible() {
            // GPUI 的动作在冒泡阶段**默认阻断**传播；补全拦截器无条件绑定在
            // `Input` 上，菜单不可见时必须显式放行，后面的 `editor::Enter` /
            // `IndentInline` / 方向键才会继续执行。
            cx.propagate();
            return;
        }
        let Some(editor) = self.focused_completion_editor(window, cx) else {
            // 焦点在编辑区里的查找框/重命名框：这个 Esc 不属于补全。
            cx.propagate();
            return;
        };
        // 只关补全，不再透传给 `Input` 的 Escape（那会清选区/退出 vim 插入）。
        cx.stop_propagation();
        self.completion.hide_in(&editor, cx);
        cx.notify();
    }

    /// 重命名面板（F2）：开则关、关则开。
    pub(super) fn toggle_rename(&mut self, _: &RenameSymbol, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_panel.take().is_some() {
            if let Some(editor) = self.active_text_editor(cx) {
                editor.read(cx).focus_handle.clone().focus(window, cx);
            }
            cx.notify();
            return;
        }
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        // 光标不在符号上时不开面板：改名没有意义。
        if editor.read(cx).word_at_cursor().is_empty() {
            return;
        }

        // 先问服务器「这里能重命名吗」（`textDocument/prepareRename`）。
        //
        // 对照 LSP 规范：服务器返回的 `range` 比客户端按词边界猜的更准
        // （例如 `foo.bar` 只应替换 `bar`），且能在**不可重命名**的位置
        // （关键字、字面量）明确拒绝。此前不问，用户在这些位置也会看到
        // 输入框、输完却没有效果。
        if let Some((client, uri)) = self
            .active_lsp_client(cx)
            .zip(self.active_lsp_session().map(|s| s.uri().clone()))
        {
            let position = editor.read(cx).lsp_cursor_position();
            let handle = self.window_handle.unwrap_or_else(|| window.window_handle());
            cx.spawn_in(window, async move |this, cx| {
                match client.prepare_rename(&uri, position).await {
                    // 服务器说可重命名：开面板。placeholder 比词边界更准。
                    Ok(Some(response)) => {
                        let original = match response {
                            lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
                                placeholder,
                                ..
                            } => Some(placeholder),
                            lsp_types::PrepareRenameResponse::DefaultBehavior {
                                default_behavior: false,
                            } => {
                                this.update_in(cx, |this, _window, cx| {
                                    this.show_notification(
                                        "此处不可重命名",
                                        NotificationKind::Warning,
                                        cx,
                                    );
                                })
                                .ok();
                                return;
                            }
                            _ => None,
                        };
                        this.update_in(cx, |this, window, cx| {
                            this.open_rename_panel(editor, handle, original, window, cx);
                        })
                        .ok();
                    }
                    // 服务器明确拒绝：不开面板，给用户一句反馈。
                    Ok(None) => {
                        this.update_in(cx, |this, _window, cx| {
                            this.show_notification("此处不可重命名", NotificationKind::Warning, cx);
                        })
                        .ok();
                    }
                    // 服务器**明确拒绝**（如 "No references found at
                    // position"）：这不是网络问题，是真的不可重命名。
                    // 实测 rust-analyzer 对关键字/无引用位置就回这个错。
                    Err(e) if is_rename_rejection(&e) => {
                        log::debug!("lsp: prepareRename rejected: {e}");
                        this.update_in(cx, |this, _window, cx| {
                            this.show_notification("此处不可重命名", NotificationKind::Warning, cx);
                        })
                        .ok();
                    }
                    // 其它失败（超时、方法未实现）：退回按词边界的老行为，
                    // 不要因为一次传输问题就禁掉功能。
                    Err(e) => {
                        log::debug!("lsp: prepareRename failed, falling back: {e}");
                        this.update_in(cx, |this, window, cx| {
                            this.open_rename_panel(editor, handle, None, window, cx);
                        })
                        .ok();
                    }
                }
            })
            .detach();
            return;
        }

        // 没有 LSP：直接开面板（按词边界）。
        let handle = self.window_handle.unwrap_or_else(|| window.window_handle());
        self.open_rename_panel(editor, handle, None, window, cx);
    }

    /// 打开重命名面板（`prepareRename` 通过后的落点）。
    pub(super) fn open_rename_panel(
        &mut self,
        editor: Entity<InputState>,
        handle: gpui::AnyWindowHandle,
        original: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = rename::RenamePanel::new(
            cx.entity().downgrade(),
            editor,
            handle,
            original,
            window,
            cx,
        );
        panel.update(cx, |p, cx| p.focus(window, cx));
        self.rename_panel = Some(panel);
        cx.notify();
    }

    /// 文档符号面板（cmd-shift-o）：开则关、关则请求符号列表后打开。
    pub(super) fn toggle_symbols(&mut self, _: &DocumentSymbols, window: &mut Window, cx: &mut Context<Self>) {
        if self.symbols_panel.take().is_some() {
            if let Some(editor) = self.active_text_editor(cx) {
                editor.read(cx).focus_handle.clone().focus(window, cx);
            }
            cx.notify();
            return;
        }
        let Some((editor, client, uri)) = self.lsp_context(cx) else {
            return;
        };
        let handle = self.window_handle.unwrap_or_else(|| window.window_handle());
        // 先建空面板（立刻给反馈），符号到了再填充。
        let panel = symbols::SymbolsPanel::new(editor.clone(), Vec::new(), handle, cx);
        self.symbols_panel = Some(panel.clone());

        cx.spawn(async move |_this, cx| {
            let Ok(response) = client.document_symbols(&uri).await else {
                return;
            };
            cx.update_entity(&editor, |state, cx| {
                state.set_pending_symbols(response);
                // 结果是异步到达的，必须在**这里** notify：下面那句
                // `cx.notify()` 发生在任务创建之前，对后续到达的结果无效。
                // 少了这次 notify，`drain_lsp_results` 不会被触发，符号面板
                // 拿不到结果。
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 请求 LSP 文档高亮（光标处符号的所有出现位置）。
    ///
    /// 结果覆盖编辑器的「同词高亮」：服务器按语义作用域算，不会把同名但
    /// 不同作用域的符号混在一起。
    pub(super) fn request_document_highlight(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let Some(client) = self.active_lsp_session().and_then(|s| s.client().cloned()) else {
            return;
        };
        // 每次光标移动都请求会打挂服务器：只在光标真的换了位置时才发。
        let cursor = editor.read(cx).cursor();
        if self.last_highlight_cursor == Some(cursor) {
            return;
        }
        self.last_highlight_cursor = Some(cursor);
        let Some(uri) = self.active_lsp_session().map(|s| s.uri().clone()) else {
            return;
        };
        let position = editor.read(cx).lsp_cursor_position();

        cx.spawn(async move |_this, cx| {
            let Ok(highlights) = client.document_highlight(&uri, position).await else {
                return;
            };
            cx.update_entity(&editor, |state, cx| {
                let ranges =
                    crate::editor::lsp::features::to_highlight_ranges(state.text(), highlights);
                state.set_lsp_highlights(Some(ranges));
                cx.notify();
            });
        })
        .detach();
    }

    /// 请求签名帮助：光标停在 `(` / `,` 之后时显示当前函数签名。
    ///
    /// 与 hover 共用同一张浮层（同时只会显示一个），但独立请求——
    /// 签名帮助的触发条件（在参数列表内）与 hover（在标识符上）不同。
    pub(super) fn request_signature_help(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };

        // 先取快照再判断：后面的 `editor.update` 需要可变借用，不能一边读
        // state 一边在同一个表达式里调它。
        let (cursor, in_params, popover_anchor, prev_char) = {
            let state = editor.read(cx);
            let cursor = state.cursor();
            let text = state.text();
            (
                cursor,
                signature_trigger_for(text, cursor),
                state.hover_popover().map(|(anchor, _)| anchor),
                char_before(text, cursor),
            )
        };

        if !in_params {
            // 光标离开参数列表：签名浮层不能继续挂着。只清自己那张卡，
            // 不碰用户可能正在看的 hover。
            self.last_signature_cursor = None;
            let owned = self.signature_help_active
                && popover_anchor.is_some()
                && popover_anchor == self.signature_hover_anchor;
            self.signature_help_active = false;
            self.signature_hover_anchor = None;
            if owned {
                editor.update(cx, |state, cx| {
                    state.clear_hover_popover();
                    cx.notify();
                });
            }
            return;
        }

        // 有浮层时只允许刷新「自己」那张签名卡。普通 hover 仍然优先，
        // 不能被签名帮助覆盖（鼠标悬停时用户想看的是注释）。
        if popover_anchor.is_some() {
            let owned = self.signature_help_active
                && popover_anchor.is_some()
                && popover_anchor == self.signature_hover_anchor;
            if !owned {
                self.signature_help_active = false;
                self.signature_hover_anchor = None;
                return;
            }
        }

        if self.last_signature_cursor == Some(cursor) {
            return;
        }
        let Some(client) = self.active_lsp_session().and_then(|s| s.client().cloned()) else {
            return;
        };
        let Some(uri) = self.active_lsp_session().map(|s| s.uri().clone()) else {
            return;
        };

        self.last_signature_cursor = Some(cursor);
        // 请求代号：慢响应回来时如果光标已经移动/发了新请求，直接丢弃，
        // 避免旧签名覆盖新签名。
        self.signature_request_generation = self.signature_request_generation.wrapping_add(1);
        let generation = self.signature_request_generation;
        let was_active = self.signature_help_active;

        let position = editor.read(cx).lsp_cursor_position();
        let trigger_char = match prev_char {
            Some(c @ ('(' | ',')) => Some(c.to_string()),
            _ => None,
        };
        let context = lsp_types::SignatureHelpContext {
            trigger_kind: if trigger_char.is_some() {
                lsp_types::SignatureHelpTriggerKind::TRIGGER_CHARACTER
            } else {
                lsp_types::SignatureHelpTriggerKind::CONTENT_CHANGE
            },
            trigger_character: trigger_char,
            is_retrigger: was_active,
            active_signature_help: None,
        };

        cx.spawn(async move |this, cx| {
            let reply = client
                .signature_help_with_context(&uri, position, Some(context))
                .await;
            this.update(cx, |this, cx| {
                if this.signature_request_generation != generation {
                    return;
                }
                let Some(active) = this.active_text_editor(cx) else {
                    return;
                };
                if active.entity_id() != editor.entity_id() {
                    return;
                }

                // `editor.update` 里拿不到 `this` 的可变借用（`this` 已经
                // 被本闭包借用），所以先把结果算成一个局部状态，回到外层
                // 再写 Editor 字段。
                let outcome = editor.update(cx, |state, cx| {
                    if state.cursor() != cursor || !signature_trigger_for(state.text(), cursor) {
                        return None;
                    }
                    match reply {
                        Ok(Some(help)) => {
                            let contents = crate::editor::lsp::features::signature_text(&help);
                            if contents.trim().is_empty() {
                                return None;
                            }
                            let contents =
                                crate::editor::hover::HoverInfo::from_plain_text(contents, cx);
                            state.set_pending_hover(contents, cursor);
                            Some(true)
                        }
                        // 服务器没有签名或请求失败：清掉自己那张卡，避免
                        // 已经离开调用点时还显示旧签名。
                        _ => {
                            if was_active {
                                state.clear_hover_popover();
                            }
                            Some(false)
                        }
                    }
                });

                match outcome {
                    Some(true) => {
                        this.signature_help_active = true;
                        this.signature_hover_anchor = Some(cursor);
                        cx.notify();
                    }
                    Some(false) => {
                        this.signature_help_active = false;
                        this.signature_hover_anchor = None;
                        cx.notify();
                    }
                    None => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// 光标是否处于「参数列表内」——即前面有未闭合的 `(`。
    ///
    /// 只做括号配平的粗判：不解析字符串/注释里的括号。签名帮助是提示性的，
    /// 偶尔多弹一次比引入一套词法分析划算。
    /// 打开 Code Action 选择菜单（快速修复，cmd-.）。
    ///
    /// 请求当前行范围和其上重叠的诊断；服务器返回多条时用 `PopupMenu`
    /// 列出候选（首选与可用项排前），不再静默只应用第一条。再次触发同一
    /// 快捷键会关闭已打开的菜单。
    pub(super) fn apply_code_action(&mut self, _: &CodeAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.code_action_menu.is_some() {
            self.close_code_action_menu(Some(window), cx);
            return;
        }
        let Some((editor, client, uri)) = self.lsp_context(cx) else {
            return;
        };
        let (line_range, context_diagnostics, menu_position) = {
            let state = editor.read(cx);
            let text = state.text();
            let row = text.byte_to_line_idx(state.cursor().min(text.len()), ropey::LineType::LF);
            let line_start = text.line_start_offset(row);
            let line_end = text.line_content_end_offset(row);
            let line_range = lsp_types::Range::new(
                crate::editor::lsp::features::offset_to_position(text, line_start),
                crate::editor::lsp::features::offset_to_position(text, line_end),
            );
            let context_diagnostics = state
                .diagnostics()
                .map(|set| code_action_context_diagnostics(text, set, line_start..line_end))
                .unwrap_or_default();
            let position = state.cursor_bounds().map(|bounds| {
                gpui::point(
                    bounds.origin.x,
                    bounds.origin.y + bounds.size.height + px(2.0),
                )
            });
            (line_range, context_diagnostics, position)
        };
        let menu_position = menu_position.unwrap_or_else(|| gpui::point(px(80.0), px(120.0)));
        let request_editor = editor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(response) = client
                .code_actions(&uri, line_range, context_diagnostics)
                .await
            else {
                return;
            };
            if response.is_empty() {
                let request_editor = request_editor.clone();
                this.update_in(cx, |this, _window, cx| {
                    if this
                        .active_text_editor(cx)
                        .is_some_and(|active| active == request_editor)
                    {
                        this.show_notification("没有可用的代码操作", NotificationKind::Info, cx);
                    }
                })
                .ok();
                return;
            }
            let action_client = client.clone();
            let action_uri = uri.clone();
            this.update_in(cx, |this, window, cx| {
                // 请求期间用户切走了标签：不要把菜单弹到另一个文件上。
                if this
                    .active_text_editor(cx)
                    .is_none_or(|active| active != request_editor)
                {
                    return;
                }
                this.open_code_action_menu(
                    request_editor,
                    action_client,
                    action_uri,
                    response,
                    menu_position,
                    window,
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    /// 把服务器返回的 Code Action 列表变成可选择菜单。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_code_action_menu(
        &mut self,
        editor: Entity<InputState>,
        client: std::sync::Arc<crate::editor::lsp::client::LspClient>,
        uri: lsp_types::Url,
        actions: lsp_types::CodeActionResponse,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::Focusable as _;

        self.code_action_menu.take();
        self._code_action_menu_subscription.take();
        let host = cx.entity();
        let dismiss_host = cx.entity().downgrade();
        let menu = crate::editor::code_action_menu::build_menu(
            actions,
            window,
            cx,
            move |_index, action, window, cx| {
                let editor = editor.clone();
                let client = client.clone();
                let uri = uri.clone();
                host.update(cx, |this, cx| {
                    this.close_code_action_menu(Some(window), cx);
                    this.execute_code_action(editor, client, uri, action, window, cx);
                });
            },
        );
        let subscription = window.subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _, cx| {
            let _ = dismiss_host.update(cx, |this: &mut Editor, cx| {
                this.code_action_menu = None;
                this._code_action_menu_subscription = None;
                this.code_action_menu_position = None;
                this.code_action_restore_focus = true;
                cx.notify();
            });
        });
        let handle = menu.focus_handle(cx);
        window.focus(&handle, cx);
        self.code_action_menu = Some(menu);
        self._code_action_menu_subscription = Some(subscription);
        self.code_action_menu_position = Some(position);
        self.code_action_restore_focus = false;
        cx.notify();
    }

    pub(super) fn close_code_action_menu(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let had = self.code_action_menu.take().is_some();
        self._code_action_menu_subscription = None;
        self.code_action_menu_position = None;
        if !had {
            return;
        }
        if let Some(window) = window {
            self.code_action_restore_focus = false;
            self.restore_code_action_focus(window, cx);
        } else {
            self.code_action_restore_focus = true;
        }
        cx.notify();
    }

    pub(super) fn restore_code_action_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.active_text_editor(cx) {
            let focus = editor.read(cx).focus_handle.clone();
            focus.focus(window, cx);
        }
    }

    /// 执行用户从菜单中选择的 Code Action。
    ///
    /// 与旧实现不同：`edit` 与 `command` 同时存在时按 LSP 规范先应用
    /// `edit` 再执行 `command`；`Command` 形态直接执行服务器命令。
    pub(super) fn execute_code_action(
        &mut self,
        editor: Entity<InputState>,
        client: std::sync::Arc<crate::editor::lsp::client::LspClient>,
        uri: lsp_types::Url,
        action: lsp_types::CodeActionOrCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| match action {
            lsp_types::CodeActionOrCommand::Command(command) => {
                if let Err(error) = client
                    .execute_command(&command.command, command.arguments.unwrap_or_default())
                    .await
                {
                    log::warn!("lsp: executeCommand `{}` failed: {error}", command.command);
                }
            }
            lsp_types::CodeActionOrCommand::CodeAction(action) => {
                let action = match client.resolve_code_action(action).await {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        log::debug!("lsp: codeAction/resolve failed: {error}");
                        return;
                    }
                };
                if let Some(edits) = action
                    .edit
                    .as_ref()
                    .and_then(|edit| crate::editor::lsp::features::edits_for_uri(edit, &uri))
                {
                    this.update_in(cx, |_this, _window, cx| {
                        editor.update(cx, |state, cx| {
                            crate::editor::lsp::session::apply_text_edits(state, edits, cx);
                        });
                    })
                    .ok();
                }
                if let Some(command) = action.command.as_ref()
                    && let Err(error) = client
                        .execute_command(
                            &command.command,
                            command.arguments.clone().unwrap_or_default(),
                        )
                        .await
                {
                    log::warn!("lsp: executeCommand `{}` failed: {error}", command.command);
                }
            }
        })
        .detach();
    }

    /// 请求 LSP Inlay Hint（可见区间的）。
    ///
    /// 按「首个可见行 .. 末个可见行」请求，而不是全文件——服务器算全文件
    /// 的 hint 在大文件上很慢，而用户一次只能看到几十行。
    pub(super) fn request_inlay_hints(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        let Some(client) = self.active_lsp_session().and_then(|s| s.client().cloned()) else {
            return;
        };
        // 服务器没有声明（也没有动态注册）该能力时不发请求：部分服务器
        // 对未知方法直接回错误，日志会被噪声刷满。
        if !client.supports_inlay_hints() {
            return;
        }
        let Some(uri) = self.active_lsp_session().map(|s| s.uri().clone()) else {
            return;
        };
        let Some(range) = editor.read(cx).visible_lsp_range() else {
            return;
        };
        // 可见区间 + 文本版本 + 文件 + 服务器刷新代际都没变才跳过：文本一变，
        // 旧 hint 的字节偏移就全部失效（`bump_text_version` 也会先清空），
        // 必须重发；服务器发 `workspace/inlayHint/refresh` 时同理。
        let text_version = editor.read(cx).text_version;
        let refresh_generation = client.inlay_refresh_generation();
        let key = (uri.clone(), text_version, refresh_generation, range);
        if self.last_inlay_request.as_ref() == Some(&key) {
            return;
        }
        self.last_inlay_request = Some(key);
        let request_seq = editor.update(cx, |state, _| state.begin_inlay_hint_request());

        cx.spawn(async move |_this, cx| {
            let Ok(hints) = client.inlay_hints(&uri, range).await else {
                return;
            };
            cx.update_entity(&editor, |state, cx| {
                // 请求在飞时文本又改了：Position → 字节偏移的换算已经不可信。
                if state.text_version != text_version {
                    return;
                }
                let data = crate::editor::lsp::features::to_inlay_hints(state.text(), hints);
                if !state.set_inlay_hints_if_current(request_seq, data) {
                    return;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 安排延迟收起 hover 浮层。
    ///
    /// 调用方：鼠标移出正文（[`Self::hover_pointer_off_target`]）、当前标签
    /// 没有 LSP 会话。启动前会先挡掉「键盘接管」「指针在卡片上」两种情形。
    ///
    /// 与 Zed 的 `hiding_delay_task` 同构：收起被推迟 `HOVER_HIDING_DELAY`，
    /// 让指针有机会移到浮层上操作里面的内容；期间若鼠标又回到符号上，
    /// `HoverState::on_mouse_moved` 会取消这个任务。
    pub(super) fn schedule_hover_hide(&mut self, cx: &mut Context<Self>) {
        // `target` 是承载浮层状态的 `InputState`（绘制读的是它），
        // `owner` 是 `Editor` 自身——`HoverState` 只清自己的计时器，
        // 清 `InputState` 上的浮层状态得由 `Editor` 走 `hide_in`。
        let Some(target) = self.active_text_editor(cx) else {
            return;
        };
        // 浮层被键盘接管时不安排隐藏 —— 用户正在用 hjkl 看内容。
        if target.read(cx).hover_keyboard_takeover() {
            return;
        }
        // 指针已经在浮层上就别安排了：延迟到期后 `hide_in` 虽然会因这个
        // 标记而跳过收起，但白等 300ms 再让用户看着卡片不动毫无意义。
        if target.read(cx).hover_pointer_inside() {
            return;
        }
        let owner = cx.entity().downgrade();
        self.hover.schedule_hide(cx, move |async_cx| {
            // 延迟到期时实体可能已销毁 —— `update` 返回 `None` 即「无需处理」。
            // 到期也要再问一次：300ms 里指针可能进了卡片、键盘可能接管了。
            owner
                .update(async_cx, |this, cx| {
                    let guarded = target.update(cx, |state, _| {
                        state.hover_keyboard_takeover() || state.hover_pointer_inside()
                    });
                    if guarded {
                        return;
                    }
                    this.hover.hide_in(&target, cx);
                    cx.notify();
                })
                .ok();
        });
    }

    /// 指针离开了 hover 的**目标**（落进 gutter/行号栏，Zed
    /// `element/mouse.rs` 里 `text_hitbox` 不 hovered 的情形）。
    ///
    /// 判定本身在 [`hover::HoverState::off_target_action`]（Zed `hover_at(...
    /// None, position)` 的三支），这里只负责执行：
    ///
    /// 1. 没有卡片 → 作废在飞请求；
    /// 2. 在走远且计时器已排 → 不动它，让计时器跑完；
    /// 3. 在靠近 / 还没起表 → 重启延迟隐藏，给指针时间赶到浮层上。
    ///
    /// `mouse_position` 给 `None` 时判不了远近，一律按「不在靠近」处理 ——
    /// 与 Zed `if let Some(mouse_position) = ...` 的默认值一致。
    pub(super) fn hover_pointer_off_target(
        &mut self,
        mouse_position: Option<gpui::Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.active_text_editor(cx) else {
            return;
        };
        // 键盘接管 / 指针已在卡片上：Zed 由 `hover_state.focused(..)` 与卡片的
        // `stop_propagation` 提前挡掉，我们放在这里省得白跑一遍距离计算。
        if target.read(cx).hover_keyboard_takeover() || target.read(cx).hover_pointer_inside() {
            return;
        }
        let action = {
            let state = target.read(cx);
            self.hover.off_target_action(
                state.hover_popover().is_some(),
                mouse_position,
                state.hover_popover_bounds(),
            )
        };
        match action {
            hover::OffTargetAction::CancelRequest => self.hover.cancel_request(&target, cx),
            hover::OffTargetAction::KeepHidingDelay => {}
            hover::OffTargetAction::ScheduleHide => self.schedule_hover_hide(cx),
        }
    }

    /// 取走后台算好的 hover / 补全 / 符号结果。
    ///
    /// 在 `render` 里调用：后台任务完成时只能把结果放进 `InputState` 的槽，
    /// 真正的浮层状态在 `Editor` 上，需要一个时机把它们搬过来。渲染前是最
    /// 自然的时机——不额外起任务，且保证下一帧就能看到。
    /// 补全文档：为选中候选准备 Markdown 实体，必要时异步 `completionItem/resolve`。
    ///
    /// - 初始响应自带文档：在这里建一次 `Markdown` 实体，供绘制阶段内联排版。
    /// - 初始无文档且服务器支持 resolve：选中时发一次请求；结果回填候选与
    ///   `InputState` 绘制快照（文档面板随即出现），同一候选不重复请求。
    pub(super) fn ensure_completion_documentation(
        &mut self,
        editor: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) {
        if !self.completion.is_visible() {
            return;
        }
        if let Some((id, doc)) = self.completion.selected_doc_needing_markdown() {
            let markdown = cx.new(|cx| crate::editor::markdown::Markdown::new(doc, cx));
            self.completion
                .set_documentation_markdown(id, markdown.clone());
            editor.update(cx, |state, _cx| {
                state.set_completion_candidate_documentation(id, None, Some(markdown));
            });
        }
        let Some(client) = self.active_lsp_client(cx) else {
            return;
        };
        let supports_resolve = client.supports_completion_resolve();
        let Some((id, item)) = self.completion.take_doc_resolve_request(supports_resolve) else {
            return;
        };
        let editor = editor.clone();
        cx.spawn(async move |this, cx| {
            let Ok(resolved) = client.resolve_completion(item).await else {
                return;
            };
            let documentation = crate::editor::lsp::features::completion_documentation(&resolved);
            let _ = this.update(cx, |this, cx| {
                let markdown = documentation.as_ref().map(|doc| {
                    cx.new(|cx| crate::editor::markdown::Markdown::new(doc.clone(), cx))
                });
                this.completion.apply_resolved_documentation(
                    id,
                    resolved,
                    documentation.clone(),
                    markdown.clone(),
                );
                editor.update(cx, |state, cx| {
                    if state.set_completion_candidate_documentation(id, documentation, markdown) {
                        cx.notify();
                    }
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn drain_lsp_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_text_editor(cx) else {
            return;
        };
        // 焦点离开编辑区（切到终端 / 状态栏菜单 / 查找框）时收起补全。
        // 菜单是 `defer_draw` 画在编辑区上的，不主动收会一直悬在窗口里。
        if self.completion.is_visible() && !editor.read(cx).focus_handle.is_focused(window) {
            self.completion.hide_in(&editor, cx);
        }
        // 只在「可见性变化」时记录：`drain_lsp_results` 每帧都跑，逐帧打
        // 会瞬间灌满日志文件（实测一次会话 6.9 万行），把有用线索冲掉。
        // 去重状态放在本 Editor 上（不用 `thread_local!`），理由见
        // `Editor::last_completion_visible_log`。
        {
            let visible = self.completion.is_visible();
            if self.last_completion_visible_log.replace(visible) != visible {
                log::info!("lsp: completion 可见性 -> {visible}");
            }
        }
        self.hover.take_pending(&editor, cx);
        // 先校验旧菜单是否还对得上当前编辑器/光标，再取新结果：
        // 点鼠标、方向键、切 tab 这些路径没有文本变更事件，只能在这里收口。
        self.completion.validate(&editor, cx);
        self.completion.take_pending(&editor, cx);
        self.ensure_completion_documentation(&editor, cx);
        // Enter 落到 `InputState::enter`（CompletionConfirm 键位没接住）时，
        // 这里补上确认动作。`enter` 已经吞掉了换行，不能让用户什么都得不到。
        if editor.update(cx, |state, _| state.take_completion_accept_request()) {
            log::info!("lsp: completion 处理 Enter/Tab 兜底请求");
            self.completion_confirm(&CompletionConfirm, window, cx);
        }
        if let Some(panel) = self.symbols_panel.clone() {
            let response = editor.update(cx, |state, _| state.take_pending_symbols());
            if let Some(response) = response {
                let symbols = crate::editor::lsp::features::flatten_symbols(
                    editor.read(cx).text(),
                    &response,
                );
                panel.update(cx, |p, _| p.set_symbols(symbols));
            }
        }
    }

    /// 测试用：把当前 tab 的 LSP 会话 uri 设成给定值。
    ///
    /// `open_lsp_location` 用「会话 uri 是否等于目标 uri」判断同文件跳转；
    /// 测试里没有真实服务器，所以直接注入。
    #[cfg(test)]
    pub(crate) fn set_session_uri_for_test(&mut self, uri: lsp_types::Url) {
        if let Some(id) = self.active_file_id.clone()
            && let Some(file) = self.open_files.iter_mut().find(|f| f.id == id)
            && let Some(session) = file.lsp.as_mut()
        {
            session.set_uri_for_test(uri);
        }
    }

    /// 测试用：直接走 `open_lsp_location` 这条跳转路径。
    #[cfg(test)]
    pub(crate) fn open_lsp_location_for_test(
        &mut self,
        location: &lsp_types::Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_lsp_location(location, None, window, cx);
    }

    /// 补全键的归属编辑器：不仅要是当前 tab，还必须**真的持有焦点**。
    ///
    /// 补全键无条件绑在 `Input` 上，因此编辑区内的查找框/重命名框也会
    /// 派发到这些 action；若只看 `completion.is_visible()`，用户在查找框按
    /// Enter 会把候选插进背后的代码编辑器。焦点不匹配时一律放行。
    pub(super) fn focused_completion_editor(&self, window: &Window, cx: &App) -> Option<Entity<InputState>> {
        let editor = self.active_text_editor(cx)?;
        editor
            .read(cx)
            .focus_handle
            .is_focused(window)
            .then_some(editor)
    }


    /// 状态栏 LSP chip → 弹出**当前这一个服务器**的控制菜单。
    ///
    /// 菜单出现在 **chip 正上方**（见 `render_status_menu` 的
    /// `Anchor::BottomRight`）：状态栏在窗口底部，往上下开是唯一不会挡住
    /// 编辑区的方向。
    pub(super) fn open_lsp_menu(
        &mut self,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::editor::lsp_menu::LspMenu;

        // 图片、diff 视图没有可分析的文本，点了不该弹东西。
        // 远程文件**要**弹：服务器跑在那台主机上，启停都在这个菜单里。
        let Some(tab_id) = self.active_file_id.clone() else {
            return;
        };
        if let Some(file) = self.open_files.iter().find(|f| f.id == tab_id)
            && (file.image().is_some()
                || file.diff().is_some()
                || file.log().is_some()
                || file.problems().is_some())
        {
            return;
        }

        // 点开菜单是「用户正在等一个答案」的时刻，而候选链很可能还没探过
        // （UI 路径一律只读缓存：远端是网络往返，本机是子进程冷启动）。先交给
        // 后台补探：探完 `notify`，菜单与 chip 上的名字会从语言名补成真正的
        // 命令名。
        let active = self.open_files.iter().find(|f| f.id == tab_id).map(|f| {
            let language = f
                .lsp
                .as_ref()
                .map(|s| s.language_id().to_string())
                .or_else(|| f.editor_state.read(cx).language().map(|l| l.to_string()))
                .unwrap_or_default();
            (language, f.ssh_config.clone())
        });
        if let Some((language, ssh_config)) = active
            && !language.is_empty()
        {
            self.warm_lsp_chain(&language, ssh_config.as_ref(), true, cx);
        }

        let Some(snapshot) = self.active_lsp_snapshot(cx) else {
            return;
        };
        let weak = cx.entity().downgrade();
        let dismiss_weak = cx.entity().downgrade();
        // `LspMenu::new` 要 `Context<LspMenu>`，所以走 `cx.new` 而不能直接把
        // `Context<Editor>` 递过去。
        let menu = cx.new(|cx| LspMenu::new(weak, snapshot, cx));
        let subscription = window.subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _, cx| {
            let _ = dismiss_weak.update(cx, |this: &mut Editor, cx| {
                this.lsp_menu = None;
                this._lsp_menu_subscription = None;
                cx.notify();
            });
        });
        // 抢焦点：Escape 的 keybinding 挂在菜单的 key context 上，不聚焦就
        // 收不到。`track_focus` 只是「跟踪」，不等于「获得」。
        let handle = menu.read(cx).focus_handle();
        window.focus(&handle, cx);
        self.lsp_menu = Some(menu);
        self._lsp_menu_subscription = Some(subscription);
        self.lsp_menu_position = position;
        // 开 LSP 菜单时关掉语言菜单，两个浮层不叠在一起。
        self.language_menu = None;
        self._language_menu_subscription = None;
        cx.notify();
    }

    /// 让这台主机（本机或远端）的候选链在后台探完，探完再重画一次状态栏。
    ///
    /// UI 侧读的全是 `registry` 的缓存，且**绝不做 I/O**（见
    /// [`crate::editor::lsp::LspManager::configured_command_on`]）——远端探测是一次
    /// 同步 SSH 往返，本机探测是一次子进程冷启动（冷机器上实测 5s+），而
    /// chip 每帧都要问一次服务器名，放在渲染路径上就等于把这些成本按帧交。
    /// 代价是第一次打开文件时「还不知道」，chip 只能退回语言名/「未启动」。
    /// 这里把探测交给后台线程：结果落回同一个缓存，任务完成时 `notify`
    /// 一次，chip 自己就补上真正的命令名。
    ///
    /// 只在「开标签 / 点开菜单」这类事件上调，不在 `render` 里调：待探列表
    /// 本身只是缓存读，但每帧 spawn 一个后台任务毫无意义。
    ///
    /// `allow_cooldown_retry` 只给「用户触发」的那次调用：冷却期结束后自动
    /// 补探一次，**只补一次**。不设上限的话，一次失败会变成每 30 秒一轮的
    /// 自我永续——每轮都是一次连不上主机的 SSH 超时。
    pub(super) fn warm_lsp_chain(
        &mut self,
        language: &str,
        ssh_config: Option<&crate::ssh::SshConnectionConfig>,
        allow_cooldown_retry: bool,
        cx: &mut Context<Self>,
    ) {
        let pending = crate::editor::lsp::LspManager::pending_chain_probe(cx, language, ssh_config);
        // 探测任务要活到后台线程结束，先把配置拷成自己的。
        let ssh = ssh_config.cloned();
        if pending.is_empty() {
            // 待探列表为空也可能是「主机不可达，正在 30 秒冷却期里」——那之后
            // 没人会再去问一次，chip 会一直停在「还不知道」。排一次延迟重试。
            if !allow_cooldown_retry {
                return;
            }
            let Some(delay) =
                crate::editor::lsp::LspManager::chain_probe_cooldown(cx, language, ssh.as_ref())
            else {
                return;
            };
            // 守卫在这里就占住：冷却期里只允许存在一个重试定时器。
            let Some(guard) =
                crate::editor::lsp::registry::begin_chain_probe(language, ssh.as_ref())
            else {
                return;
            };
            let language = language.to_string();
            cx.spawn(async move |this, cx| {
                let _guard = guard;
                cx.background_executor().timer(delay).await;
                // 释放占用，让真正的探测能拿到守卫。
                drop(_guard);
                if let Some(entity) = this.upgrade() {
                    entity.update(cx, |editor, cx| {
                        // 补探只补一次：这次再失败就等下一次用户触发。
                        editor.warm_lsp_chain(&language, ssh.as_ref(), false, cx);
                    });
                }
            })
            .detach();
            return;
        }
        // 同一 (主机, 语言) 只允许一个探测任务在飞：连开 N 个远端文件不该
        // 叠出 N 个把同一串超时各撞一遍的任务。守卫随任务移动，任务结束
        // （或被取消）时自动注销。
        let Some(guard) = crate::editor::lsp::registry::begin_chain_probe(language, ssh.as_ref())
        else {
            return;
        };
        log::debug!("lsp: warming probe cache for {language}: {pending:?}");
        cx.spawn(async move |this, cx| {
            // 守卫活到任务结束：提前 drop 会让并发的另一次调用立刻再起一个。
            let _guard = guard;
            cx.background_spawn(async move {
                crate::editor::lsp::registry::probe_commands_pending(&pending, ssh.as_ref());
            })
            .await;
            if let Some(entity) = this.upgrade() {
                entity.update(cx, |editor, cx| {
                    editor.reconcile_lsp_placeholder(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 一个标签归属的服务器根：**只读已知信息，绝不联网**。
    ///
    /// 优先级：
    /// 1. 会话已有的根（连上过，或跳转打开时显式指定）。它是进程身份的权威
    ///    ——跳进 typeshed / 依赖源码的标签挂在发起跳转的那个项目上，按落点
    ///    路径重算会算出另一个 `ServerKey`，菜单于是显示「未启动」，点 Start
    ///    还会在存根目录旁另起一个进程。
    /// 2. 远端且根还没探到 → `None`。此时任何 `root_for` 调用都是一次最长
    ///    15s 的同步 SSH 往返，而这两个调用方（菜单快照、按 key 找标签）都
    ///    跑在 UI 线程上。根没探到也意味着这个标签的 `start_lsp_for_tab`
    ///    还挂在 `pending_root_attach` 里、没有会话可操作，跳过它是安全的。
    /// 3. 其余走 [`crate::editor::lsp::project::root_for`]：本地是一次 `Path::exists`
    ///    遍历，远端是缓存命中（`remote_root_is_known` 已保证）。
    pub(super) fn tab_server_root(&self, file: &EditorFile) -> Option<PathBuf> {
        if let Some(root) = file.lsp.as_ref().and_then(|s| s.server_root()) {
            return Some(root.to_path_buf());
        }
        if let Some(ssh) = file.ssh_config.as_ref()
            && !crate::editor::lsp::project::remote_root_is_known(ssh, &file.path)
        {
            return None;
        }
        Some(crate::editor::lsp::project::root_for(
            Path::new(&file.path),
            file.ssh_config.as_ref(),
        ))
    }

    /// 补探落空后，把「未启动」占位收回来。
    ///
    /// 占位是在「还不知道」时就挂上的：宁可先给一个能点的入口，也别把唯一
    /// 的开启入口藏起来。补探结束后若这门语言在这台主机上确实一个候选都
    /// 没有，占位就该收回——这正是同步探测时代 `language_has_server_on`
    /// 当场答 `false` 的效果。不补这一步，一台什么都没装的机器会留下一盏
    /// 点不动的灯，用户点「启动」只会失败（本地与远端同一逻辑）。
    ///
    /// 只动 `NotStarted`：真的起过进程的标签有自己的状态机（`Starting` /
    /// `Failed`……），那些是「用户已授权的操作」的结果，不该被这里抹掉。
    pub(super) fn reconcile_lsp_placeholder(&mut self, cx: &mut Context<Self>) {
        for file in &self.open_files {
            if file.log().is_some() || file.problems().is_some() {
                continue;
            }
            let (language, is_placeholder) = {
                let state = file.editor_state.read(cx);
                (
                    state.language().map(|l| l.to_string()).unwrap_or_default(),
                    state.lsp_status() == Some(&crate::editor::lsp::status::LspStatus::NotStarted),
                )
            };
            if language.is_empty() || !is_placeholder {
                continue;
            }
            // 还有候选没探完时 `true`（保持占位）；全部探明且都没有才 `false`。
            if crate::editor::lsp::LspManager::language_has_server_on(
                cx,
                &language,
                file.ssh_config.as_ref(),
            ) {
                continue;
            }
            file.editor_state.update(cx, |state, _| {
                state.set_lsp_status(None);
            });
        }
    }

    /// 当前活动 tab 对应的服务器快照（没有服务器时为 `None`）。
    ///
    /// 快照里带 pid / 版本 / 状态，菜单与日志面板都靠它说话。
    ///
    /// 服务器还没起时**合成一个 `Stopped` 快照**而不是返回 `None`：默认关闭
    /// 下用户点状态栏 chip 的唯一目的就是「把它开起来」，此时没有快照就没菜单，
    /// 用户会被一个看得见却点不动的 chip 卡住。
    pub(super) fn active_lsp_snapshot(&self, cx: &App) -> Option<crate::editor::lsp::project::ServerSnapshot> {
        let tab_id = self.active_file_id.clone()?;
        let file = self.open_files.iter().find(|f| f.id == tab_id)?;
        // 语言以**会话**为准（服务器是按它起的），没有会话时退回标签自己的
        // 语言。必须由标签兜底：默认关闭时 `start_lsp_for_tab` 在拿不到服务器
        // 那条分支上就 `return` 了（见该函数），`file.lsp` 从未被写入——
        // 而 chip 存在的意义恰恰是这一态，点不开就等于把唯一的开启入口封死。
        // 曾经这里直接 `file.lsp.as_ref()?`，把下面那段「合成 Stopped 快照」
        // 变成不可达代码。
        let language = match file.lsp.as_ref() {
            Some(session) => session.language_id().to_string(),
            None => file
                .editor_state
                .read(cx)
                .language()
                .map(|l| l.to_string())
                .unwrap_or_default(),
        };
        if language.is_empty() {
            // 纯文本、没有语言：这门语言压根没有可接的服务器，菜单没什么可开的。
            return None;
        }
        // 根按归属算，但**不在 UI 线程上联网**：会话已有的根优先（跳转打开
        // 的文件挂的是发起方的根），远端根还没探到时直接放弃这次开菜单——
        // 那个标签此时还没有会话，chip 也不会显示，重试一次即可。
        // 口径统一由 [`Self::tab_server_root`] 提供。
        let Some(root) = self.tab_server_root(file) else {
            log::debug!(
                "lsp: skip menu, remote project root not known yet for {}",
                file.path
            );
            return None;
        };
        let key = crate::editor::lsp::project::ServerKey {
            root,
            language,
            // 远端标签要按主机区分服务器：两台机器的同名项目根是两个进程。
            ssh_config: file.ssh_config.clone(),
        };
        if let Some(found) = crate::editor::lsp::LspManager::snapshots(cx)
            .into_iter()
            .find(|s| s.key == key)
        {
            return Some(found);
        }
        // 表里没有：这门语言还没起过（默认关闭 / 用户停过）。菜单照样要能开，
        // 于是补一份最小快照——状态取 `Stopped`，菜单据此显示「Start Server」。
        Some(crate::editor::lsp::project::ServerSnapshot {
            // 命令名按目标主机挑：菜单上显示的必须是那台机器上实际会起的那个。
            command: crate::editor::lsp::LspManager::configured_command_on(
                cx,
                &key.language,
                key.ssh_config.as_ref(),
            )
            .unwrap_or_else(|| key.language.clone()),
            state: crate::editor::lsp::project::ServerState::Stopped,
            key,
            pid: None,
            version: None,
        })
    }

    /// 服务器日志标签的稳定 id：同一进程重复点 View Logs 复用同一个标签。
    pub(super) fn lsp_log_tab_id(key: &crate::editor::lsp::project::ServerKey) -> String {
        let host = match key.ssh_config.as_ref() {
            Some(cfg) => format!("{}@{}:{}", cfg.username, cfg.host, cfg.port),
            None => "local".to_string(),
        };
        format!("lsp-log:{host}:{}:{}", key.language, key.root.display())
    }

    /// 打开某个服务器的报文日志标签页（View Logs）。
    pub(crate) fn open_lsp_log_view(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::editor::lsp_log_view::LspLogView;

        let tab_id = Self::lsp_log_tab_id(key);
        // 已经开着：直接切过去，不重复建标签/轮询任务。
        if self.open_files.iter().any(|f| f.id.as_ref() == tab_id) {
            self.switch_to_file(&tab_id, cx);
            return;
        }

        // 一次查表拿标题与状态：菜单点开的那个 key 一定在表里，但服务器可能
        // 刚被停掉，那时 state 会是 Stopped，标签页顶栏照样说得清。
        let snapshot = crate::editor::lsp::LspManager::snapshots(cx)
            .into_iter()
            .find(|s| &s.key == key);
        let title = snapshot
            .as_ref()
            .map(|s| s.command.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| key.language.clone());
        let state = snapshot
            .map(|s| s.state)
            .unwrap_or(crate::editor::lsp::project::ServerState::Stopped);

        let view = cx.new(|cx| LspLogView::new(key.clone(), title.clone(), state, cx));
        // 轮询在这里起而不是在 `LspLogView::new` 里：那会儿还没有实体句柄。
        crate::editor::lsp_log_view::spawn_refresh(&view, &mut cx.to_async());
        let editor_state = cx.new(|cx| {
            let mut state = InputState::new(window, cx).multi_line(true);
            state.disabled = true;
            state
        });

        if self.open_files.is_empty() {
            self.begin_open_animation();
        }
        self.open_files.push(EditorFile {
            id: tab_id.clone().into(),
            // 日志标签没有文件路径：用 tab id 占位，但所有文件 I/O / watcher
            // 路径都显式跳过日志标签。
            path: tab_id.clone(),
            label: title.clone(),
            ssh_config: None,
            editor_state,
            original_content: String::new(),
            encoding: FileEncoding::Utf8,
            read_only: true,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading: false,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: false,
            content: TabContent::LspLog(view),
            lsp: None,
        });
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.add_tab(
                TabItem::new(&tab_id, title).with_icon(Some(Icon::Server)),
                cx,
            );
        });
        self.switch_to_file(&tab_id, cx);
        cx.notify();
    }

    /// 打开（或切到）问题标签页。
    ///
    /// 与日志标签一样，这是进程内的临时工具页：不持久化到文件树状态，
    /// 不接 LSP，也不参与保存/脏检查。
    pub(crate) fn open_problems_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::editor::problems::{PROBLEMS_TAB_ID, ProblemsView};

        if self
            .open_files
            .iter()
            .any(|f| f.id.as_ref() == PROBLEMS_TAB_ID)
        {
            self.switch_to_file(PROBLEMS_TAB_ID, cx);
            return;
        }

        let snapshot = self.collect_problems_snapshot(cx);
        let stamp = self.problems_stamp(cx);
        let host = cx.entity().downgrade();
        let view = cx.new(|cx| ProblemsView::new(host, snapshot, cx));
        let editor_state = cx.new(|cx| {
            let mut state = InputState::new(window, cx).multi_line(true);
            state.disabled = true;
            state
        });

        if self.open_files.is_empty() {
            self.begin_open_animation();
        }
        self.open_files.push(EditorFile {
            id: PROBLEMS_TAB_ID.into(),
            path: PROBLEMS_TAB_ID.to_string(),
            label: "问题".into(),
            ssh_config: None,
            editor_state,
            original_content: String::new(),
            encoding: FileEncoding::Utf8,
            read_only: true,
            pending_reload: false,
            reload_prompt_pending: false,
            is_loading: false,
            saving: false,
            close_prompt_pending: false,
            save_conflict_pending: false,
            remote_stamp: None,
            last_checked_text_version: 0,
            dirty: false,
            content: TabContent::Problems(view),
            lsp: None,
        });
        self.tab_bar.update(cx, |tab_bar, cx| {
            tab_bar.add_tab(
                TabItem::new(PROBLEMS_TAB_ID, "问题").with_icon(Some(Icon::Warning)),
                cx,
            );
        });
        self.problems_stamp = Some(stamp);
        self.switch_to_file(PROBLEMS_TAB_ID, cx);
        cx.notify();
    }

    /// 低成本探测问题快照是否可能变化：只看各文件诊断集合的变更代数。
    ///
    /// 光标移动同样会触发 InputState 观察者，但没有新诊断时代数不变，
    /// 因此这里直接返回相同指纹，跳过全量快照重建与 ProblemsView 重绘。
    pub(super) fn problems_stamp(&self, cx: &App) -> u64 {
        use std::hash::{Hash, Hasher};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for file in &self.open_files {
            if !file.supports_diagnostics() {
                continue;
            }
            let generation = file
                .editor_state
                .read(cx)
                .diagnostics()
                .map(|set| set.generation())
                .unwrap_or(0);
            if generation == 0 {
                continue;
            }
            file.id.hash(&mut hasher);
            file.path.hash(&mut hasher);
            file.label.hash(&mut hasher);
            generation.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// 聚合当前所有可诊断标签的 `DiagnosticSet`。
    pub(super) fn collect_problems_snapshot(&self, cx: &App) -> crate::editor::problems::ProblemsSnapshot {
        use crate::components::input::RopeExt as _;
        use crate::editor::problems::{ProblemEntry, ProblemGroup, ProblemsSnapshot};
        use crate::editor::syntax::DiagnosticSeverity;

        let mut snapshot = ProblemsSnapshot::default();
        for file in &self.open_files {
            if !file.supports_diagnostics() {
                continue;
            }
            let state = file.editor_state.read(cx);
            let Some(diagnostics) = state.diagnostics() else {
                continue;
            };
            if diagnostics.is_empty() {
                continue;
            }
            let text = state.text();
            let mut entries = Vec::with_capacity(diagnostics.len());
            for diagnostic in diagnostics.items() {
                let position = text.offset_to_position(diagnostic.range.start.min(text.len()));
                match diagnostic.severity {
                    DiagnosticSeverity::Error => snapshot.errors += 1,
                    DiagnosticSeverity::Warning => snapshot.warnings += 1,
                    DiagnosticSeverity::Info => snapshot.infos += 1,
                    DiagnosticSeverity::Hint => snapshot.hints += 1,
                }
                entries.push(ProblemEntry {
                    tab_id: file.id.clone(),
                    range: diagnostic.range.clone(),
                    line: position.line as usize,
                    column: position.character as usize,
                    severity: diagnostic.severity,
                    message: diagnostic.message.clone(),
                    source: diagnostic.source.clone(),
                });
            }
            entries.sort_by(|a, b| {
                b.severity
                    .cmp(&a.severity)
                    .then(a.range.start.cmp(&b.range.start))
                    .then(a.range.end.cmp(&b.range.end))
            });
            snapshot.groups.push(ProblemGroup {
                tab_id: file.id.clone(),
                label: file.label.clone(),
                path: file.path.clone(),
                entries,
            });
        }
        snapshot
    }

    /// 有问题标签开着时，把最新快照推给它；没变化就直接跳过。
    pub(super) fn refresh_problems_view(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.open_files.iter().find_map(|f| f.problems().cloned()) else {
            self.problems_stamp = None;
            return;
        };
        let stamp = self.problems_stamp(cx);
        if self.problems_stamp == Some(stamp) {
            return;
        }
        let snapshot = self.collect_problems_snapshot(cx);
        view.update(cx, |view, cx| view.set_snapshot(snapshot, cx));
        self.problems_stamp = Some(stamp);
    }

    /// 点击问题行：切到目标文件、选中诊断区间并把焦点交给编辑器。
    pub(crate) fn open_problem_entry(
        &mut self,
        tab_id: &str,
        range: &std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::components::input::RopeExt as _;

        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == tab_id) else {
            return;
        };
        // live Markdown 的真实内容在 LiveMarkdownView 里，走既有的行跳转。
        if file.live().is_some() {
            let (line, column) = {
                let state = file.editor_state.read(cx);
                let text = state.text();
                let position = text.offset_to_position(range.start.min(text.len()));
                (position.line + 1, Some(position.character + 1))
            };
            self.jump_to_line_col(tab_id, line, column, window, cx);
            return;
        }
        if file.is_loading
            || file.diff().is_some()
            || file.image().is_some()
            || file.log().is_some()
            || file.problems().is_some()
        {
            self.switch_to_file(tab_id, cx);
            return;
        }

        let editor_state = file.editor_state.clone();
        let (start, end) = {
            let state = editor_state.read(cx);
            let len = state.text().len();
            let start = range.start.min(len);
            let end = range.end.min(len).max(start);
            (start, end)
        };
        editor_state.update(cx, |state, cx| {
            state.selected_range = (start..end).into();
            state.scroll_to_center(start, cx);
            cx.notify();
        });
        self.switch_to_file(tab_id, cx);
        self.focus_editor_tab(tab_id, window, cx);
    }

    /// 找出所有「属于这个服务器 key」的标签。
    ///
    /// 判定用 `language` + 项目根一致：进程的唯一标识就是
    /// (项目根, 语言)，多个标签共享同一个进程（同一门语言开十个文件）。
    ///
    /// 根的比较按**标签自己的归属**算，且**不在 UI 线程上联网**：会话已有
    /// 的根优先，远端根还没探到的标签直接跳过（它们此刻还没有会话，见
    /// [`Self::tab_server_root`]）。口径与 `active_lsp_snapshot`、服务器表键
    /// 同源——否则这里判定的归属与菜单操作的 key 会错开。
    pub(super) fn tabs_for_server_key(
        &self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &App,
    ) -> Vec<String> {
        self.open_files
            .iter()
            .filter(|f| {
                // 日志/问题标签没有文档、不接 LSP 会话。
                if f.log().is_some() || f.problems().is_some() {
                    return false;
                }
                // 归属必须一致：本地标签只归本地 key，远端标签只归同一台主机的 key。
                //
                // 按**主机身份**比而不是整份 `SshConnectionConfig`：`os` 是连上后
                // 才探测写回的，标签与 key 各自可能在「探测前/后」两个版本上，
                // 整份比较会把同一台主机的标签全部判成不属于这个 key——
                // 服务器起来了但一个标签都接不回来。
                if crate::editor::lsp::project::host_identity(f.ssh_config.as_ref())
                    != crate::editor::lsp::project::host_identity(key.ssh_config.as_ref())
                {
                    return false;
                }
                let Some(root) = self.tab_server_root(f) else {
                    // 远端根还没探到：这个标签还没有会话（见
                    // `start_lsp_for_tab` 的挂起分支），不属于任何 key。
                    return false;
                };
                root == key.root && f.lsp_language_matches(&key.language, cx)
            })
            .map(|f| f.id.to_string())
            .collect()
    }

    /// 断开某个 key 的所有会话（只发 `didClose`，进程由调用方回收）。
    ///
    /// **不在这里 `session.stop()`**：两个调用方（Stop / Restart）都已经先让
    /// `LspManager` 把进程关掉了。再对每个标签调一次 `stop()` 就是对同一个
    /// 共享 client 并发 N+1 次 `shutdown`——每个克隆都可能在别人 `take()`
    /// 之前看到「进程还在」，于是各发一遍 `shutdown`/`exit` 并各等到超时。
    /// 这里只摘掉编辑器手里的 client 并发 `didClose`，不再重复关进程。
    pub(super) fn stop_sessions_for_key(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &mut Context<Self>,
    ) {
        for tab_id in self.tabs_for_server_key(key, cx) {
            let Some(idx) = self.open_files.iter().position(|f| f.id.as_ref() == tab_id) else {
                continue;
            };
            let editor = self.open_files[idx].editor_state.clone();
            if let Some(session) = self.open_files[idx].lsp.as_mut() {
                log::debug!("lsp: closing session for {} ({})", tab_id, key.language);
                session.close();
            }
            // 服务器停了，它上一次发布的诊断已经没有任何来源可以更新。
            // 留着会让用户继续看到旧错误，且版本门控还停在旧会话上。
            editor.update(cx, |state, _| state.reset_lsp_diagnostics());
        }
    }

    /// 把属于某个 key 的所有标签状态置为「已停止」。
    pub(super) fn mark_server_stopped(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &mut Context<Self>,
    ) {
        for tab_id in self.tabs_for_server_key(key, cx) {
            let Some(idx) = self.open_files.iter().position(|f| f.id.as_ref() == tab_id) else {
                continue;
            };
            self.open_files[idx].editor_state.update(cx, |state, _| {
                state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::Stopped));
            });
        }
    }

    /// 停止一个服务器（菜单操作，不依赖当前打开哪个文件）。
    ///
    /// 两步都要做，只做任一个都会漏：
    /// - `LspManager`：把进程从全局表里摘掉并打 stopped 标记，这样
    ///   「换个标签再切回来」不会把它复活；
    /// - `LspSession`：断开编辑器侧持有的 client。
    ///
    /// 日志桶一并回收（桶数无界，见 `lsp::log::remove_server`）。重启不走
    /// 这条路径——它调 `stop_server_for_key`，日志要留着排障。
    pub(crate) fn stop_lsp_server_for_key(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &mut Context<Self>,
    ) {
        crate::editor::lsp::LspManager::stop_server_for_key_and_purge_logs(cx, key);
        self.stop_sessions_for_key(key, cx);
        self.mark_server_stopped(key, cx);
        log::info!(
            "lsp: user stopped `{}` server for {:?}",
            key.language,
            key.root
        );
        cx.notify();
    }

    /// 启动一个服务器。
    ///
    /// 即使当前没有打开该语言的文件也要启动：进程进 `ready` 表，之后打开
    /// 第一个文件时能立刻握手，省掉一次冷启动（rust-analyzer 要几百毫秒）。
    ///
    /// **绕过全局开关**（`override_disabled`）：LSP 默认关闭，而这一条正是
    /// 用户开启它的入口。若这里也受全局开关约束，「Start Server」在默认
    /// 状态下点了没反应——用户看到 chip、点开菜单、按启动，什么都不会发生。
    /// 语言级的显式禁用不受影响（那是对某门语言的明确选择）。
    pub(crate) fn start_lsp_server_for_key(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &mut Context<Self>,
    ) {
        crate::editor::lsp::LspManager::resume_server_for_key(cx, key);
        // 先把进程拉起来；结果走 channel，握手完成前不阻塞 UI。
        crate::editor::lsp::LspManager::server_for_key_with_override(cx, key, true);
        // 有关联标签就顺便接上会话（didOpen 要全文）。
        for tab_id in self.tabs_for_server_key(key, cx) {
            self.start_lsp_for_tab(&tab_id, cx);
        }
        log::info!(
            "lsp: user started `{}` server for {:?}",
            key.language,
            key.root
        );
        cx.notify();
    }

    /// 重启一个服务器：先停 → 解标记 → 重新握手。
    ///
    /// 顺序很重要：只解标记不真停的话，`server_for_key` 会把 `ready` 里那个
    /// 半死的 client 直接投递回来，等于没重启。
    ///
    /// 走 `stop_server_for_key`（而非带清桶的 Stop 变体）：重启通常就是为了
    /// 看报文排障，日志桶必须留着。
    ///
    /// 同样绕过全局开关（理由见 [`Self::start_lsp_server_for_key`]）：重启是
    /// 用户显式操作，不该被默认关闭挡回去。
    pub(crate) fn restart_lsp_server_for_key(
        &mut self,
        key: &crate::editor::lsp::project::ServerKey,
        cx: &mut Context<Self>,
    ) {
        crate::editor::lsp::LspManager::stop_server_for_key(cx, key);
        self.stop_sessions_for_key(key, cx);
        crate::editor::lsp::LspManager::resume_server_for_key(cx, key);
        // 先把进程拉起来（绕过全局开关）；下面再给每个标签接会话。
        crate::editor::lsp::LspManager::server_for_key_with_override(cx, key, true);
        // 新会话走完整握手；旧会话在 Drop 时补发 didClose。
        for tab_id in self.tabs_for_server_key(key, cx) {
            self.start_lsp_for_tab(&tab_id, cx);
        }
        log::info!(
            "lsp: user restarted `{}` server for {:?}",
            key.language,
            key.root
        );
        cx.notify();
    }

    /// 当前活动 tab 的 LSP 客户端（无 LSP 时 None）。
    pub(super) fn active_lsp_client(
        &self,
        _cx: &App,
    ) -> Option<std::sync::Arc<crate::editor::lsp::client::LspClient>> {
        let id = self.active_file_id.clone()?;
        let file = self.open_files.iter().find(|f| f.id == id)?;
        file.lsp.as_ref()?.client().cloned()
    }

    /// 当前活动 tab 的 LSP 会话。
    pub(super) fn active_lsp_session(&self) -> Option<&crate::editor::lsp::session::LspSession> {
        let id = self.active_file_id.clone()?;
        let file = self.open_files.iter().find(|f| f.id == id)?;
        file.lsp.as_ref()
    }

    /// 可变版：需要在发请求前取走待同步的文本变更（`take_pending_change`）。
    pub(super) fn active_lsp_session_mut(&mut self) -> Option<&mut crate::editor::lsp::session::LspSession> {
        let id = self.active_file_id.clone()?;
        let file = self.open_files.iter_mut().find(|f| f.id == id)?;
        file.lsp.as_mut()
    }

}
