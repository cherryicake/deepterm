use super::*;

impl TerminalView {
    /// Hover at a view position: map the pixels to a grid cell, hit-test
    /// against the live snapshot, and refresh `hovered_link`.
    /// Shared by mouse-move hover and mouse-down click (click must not rely
    /// on a possibly stale/missing hover cache).
    pub(super) fn hover_at_position(
        &mut self,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<HoveredLink> {
        let (row, col) = {
            let terminal = self.terminal.read(cx);
            let rel = position - terminal.terminal_bounds.bounds.origin;
            if rel.x < px(0.0) || rel.y < px(0.0) {
                return None;
            }
            let cell_width = terminal.terminal_bounds.cell_width;
            let line_height = terminal.terminal_bounds.line_height;
            let content = terminal.last_content();
            let col = (rel.x.as_f32() / cell_width.as_f32()).floor() as usize;
            let row = (rel.y.as_f32() / line_height.as_f32()).floor() as usize;
            if col >= content.cols || row >= content.rows {
                return None;
            }
            (row, col)
        };
        let link = self.hit_test_link(row, col, cx);
        if self.hovered_link != link {
            self.hovered_link = link.clone();
            cx.notify();
        }
        link
    }

    /// Activate a hovered link. Returns true when the click is consumed
    /// (opened or deliberately swallowed) and must not start a selection.
    pub(super) fn activate_hovered_link(
        &self,
        link: &HoveredLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match link.kind {
            HoveredLinkKind::Url => {
                // 关键安全：仅 http(s) 经白名单二次校验后外部打开。
                crate::utils::safe_open::open_url_safely(link.url.as_ref());
                true
            }
            HoveredLinkKind::OscHyperlink => {
                let lower = link.url.as_ref().to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    crate::utils::safe_open::open_url_safely(link.url.as_ref());
                    return true;
                }
                // `file://` OSC8: fall through to OpenPath.
                if let Some(ref resolved) = link.resolved_path {
                    self.emit_open_path_for_link(
                        resolved.clone(),
                        link.line,
                        link.col,
                        link.ssh_config.clone(),
                        window,
                        cx,
                    );
                    return true;
                }
                // Unknown scheme: swallow the click so it
                // never starts a text selection.
                true
            }
            HoveredLinkKind::FilePath => {
                if let Some(ref resolved) = link.resolved_path {
                    self.emit_open_path_for_link(
                        resolved.clone(),
                        link.line,
                        link.col,
                        link.ssh_config.clone(),
                        window,
                        cx,
                    );
                }
                true
            }
        }
    }

    /// Hit-test a grid position while the link modifier is held.
    /// Priority: OSC8 hyperlink > URL regex > inferred file path.
    /// Each terminal read is scoped so the `&mut self` file-hit below never
    /// aliases a live borrow.
    fn hit_test_link(&mut self, row: usize, col: usize, cx: &App) -> Option<HoveredLink> {
        // 三种候选一次命中测试拿全（见 `link_hits_at` 的同格记忆）。
        let hits = self.link_hits_at(row, col, cx);
        // 1. Explicit OSC8 hyperlink (highest priority).
        if let Some((uri, _id, start_col, end_col)) = hits.hyperlink.as_ref()
            && let Some(link) =
                self.hovered_for_osc_uri(uri, row, *start_col, *end_col, hits.file.as_ref())
        {
            return Some(link);
        }
        // Unknown scheme: fall through to URL/file detection on the
        // display text (the visible filename may still be clickable).
        // 2. Regex URL.
        if let Some((url, start_col, end_col)) = hits.url {
            return Some(HoveredLink {
                kind: HoveredLinkKind::Url,
                url,
                row,
                start_col,
                end_col,
                resolved_path: None,
                line: None,
                col: None,
                ssh_config: None,
            });
        }
        // 3. Inferred file path.
        let hit = hits.file?;
        self.hovered_for_file_hit(&hit, row, cx)
    }

    /// 命中测试的取数层：同一格、且终端内容/视口/布局都没变时复用上次结果，
    /// 否则现算并写回记忆（见 [`LinkHitMemo`]）。
    fn link_hits_at(&mut self, row: usize, col: usize, cx: &App) -> LinkHits {
        let (generation, display_offset, cols, rows) = {
            let terminal = self.terminal.read(cx);
            let content = terminal.last_content();
            (
                terminal.content_generation,
                content.display_offset,
                content.cols,
                content.rows,
            )
        };
        if let Some(memo) = &self.link_hit_memo
            && memo.row == row
            && memo.col == col
            && memo.generation == generation
            && memo.display_offset == display_offset
            && memo.cols == cols
            && memo.rows == rows
        {
            return memo.hits.clone();
        }
        let hits = self
            .terminal
            .read(cx)
            .link_hits_at_viewport_position(row, col);
        self.link_hit_memo = Some(LinkHitMemo {
            row,
            col,
            generation,
            display_offset,
            cols,
            rows,
            hits: hits.clone(),
        });
        hits
    }

    fn hovered_for_osc_uri(
        &mut self,
        uri: &str,
        row: usize,
        start_col: usize,
        end_col: usize,
        file_hit: Option<&crate::terminal::file_link_detector::FileHit>,
    ) -> Option<HoveredLink> {
        let trimmed = uri.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(HoveredLink {
                kind: HoveredLinkKind::OscHyperlink,
                url: trimmed.to_string().into(),
                row,
                start_col,
                end_col,
                resolved_path: None,
                line: None,
                col: None,
                ssh_config: None,
            });
        }
        if lower.starts_with("file://") {
            // Display text may carry `:line:col` (e.g. `foo.rs:12` linked to
            // `file:///abs/foo.rs`); the hit test already ran the file
            // detector on the same cell, reuse that result.
            let (line, col_num) = file_hit.map(|h| (h.line, h.col)).unwrap_or((None, None));
            let is_remote = self.ssh_config.is_some();
            if is_remote {
                let remote_path = parse_file_uri_remote_path(trimmed)?;
                return Some(HoveredLink {
                    kind: HoveredLinkKind::OscHyperlink,
                    url: trimmed.to_string().into(),
                    row,
                    start_col,
                    end_col,
                    resolved_path: Some(remote_path),
                    line,
                    col: col_num,
                    ssh_config: self.ssh_config.clone(),
                });
            }
            let local_path = parse_file_uri_local_path(trimmed)?;
            // Local OSC8 file links point at absolute paths; still verify
            // existence so stale links never navigate (cached, see hover).
            if !self.cached_path_exists(&local_path) {
                return None;
            }
            return Some(HoveredLink {
                kind: HoveredLinkKind::OscHyperlink,
                url: trimmed.to_string().into(),
                row,
                start_col,
                end_col,
                resolved_path: Some(local_path.to_string_lossy().to_string()),
                line,
                col: col_num,
                ssh_config: None,
            });
        }
        None
    }

    fn hovered_for_file_hit(
        &mut self,
        hit: &crate::terminal::file_link_detector::FileHit,
        row: usize,
        cx: &App,
    ) -> Option<HoveredLink> {
        if let Some(ssh_config) = self.ssh_config.clone() {
            let cwd = self.current_remote_working_directory(cx);
            let resolved =
                crate::builtin_commands::PathResolver::resolve_remote(&hit.path, cwd.as_deref())?;
            // Hover shows immediately; existence is validated asynchronously
            // on click (SFTP round-trip must not block mouse-move).
            return Some(HoveredLink {
                kind: HoveredLinkKind::FilePath,
                url: hit.raw.clone().into(),
                row,
                start_col: hit.start_col,
                end_col: hit.end_col,
                resolved_path: Some(resolved),
                line: hit.line,
                col: hit.col,
                ssh_config: Some(ssh_config),
            });
        }
        let cwd = self.current_local_working_directory(cx);
        let ctx = crate::builtin_commands::LocalPathContext {
            working_directory: cwd.clone(),
            process_cwd: cwd,
        };
        let resolved = crate::builtin_commands::PathResolver::resolve_local(&hit.path, &ctx);
        // Existence check kills false positives (`ls` prose vs real files).
        // Both files and directories are clickable. Cached with a short TTL
        // so sweeping the mouse across one file doesn't stat per mousemove.
        if !self.cached_path_exists(&resolved) {
            return None;
        }
        Some(HoveredLink {
            kind: HoveredLinkKind::FilePath,
            url: hit.raw.clone().into(),
            row,
            start_col: hit.start_col,
            end_col: hit.end_col,
            resolved_path: Some(resolved.to_string_lossy().to_string()),
            line: hit.line,
            col: hit.col,
            ssh_config: None,
        })
    }

    /// Cached `metadata` existence check for link hover (short TTL, bounded).
    fn cached_path_exists(&mut self, path: &std::path::Path) -> bool {
        const TTL: Duration = Duration::from_secs(2);
        const MAX_ENTRIES: usize = 256;
        if let Some((exists, at)) = self.file_hover_stat_cache.get(path)
            && at.elapsed() < TTL
        {
            return *exists;
        }
        let exists = std::fs::metadata(path).is_ok();
        if self.file_hover_stat_cache.len() >= MAX_ENTRIES {
            self.file_hover_stat_cache.clear();
        }
        self.file_hover_stat_cache
            .insert(path.to_path_buf(), (exists, Instant::now()));
        exists
    }

    /// Emit `Event::OpenPath` for a clicked link. Remote paths are validated
    /// asynchronously (SFTP `metadata`) so a stale hover never opens an
    /// error tab; local paths were already validated on hover.
    fn emit_open_path_for_link(
        &self,
        resolved: String,
        line: Option<u32>,
        col: Option<u32>,
        ssh_config: Option<SshConnectionConfig>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ssh_config) = ssh_config else {
            let terminal_cwd = self
                .current_local_working_directory(cx)
                .map(|p| p.to_string_lossy().to_string());
            cx.emit(Event::OpenPath {
                path: resolved,
                line,
                col,
                ssh_config: None,
                terminal_cwd,
            });
            return;
        };
        // Remote: validate existence in the background, then emit.
        // NOTE: terminal_cwd is read inside the update below (at validation
        // completion time) so a `cd` during the SFTP round-trip still lands
        // the tree on the fresh cwd.
        cx.spawn(async move |this, cx| {
            let exists = cx
                .background_executor()
                .spawn({
                    let ssh_config = ssh_config.clone();
                    let resolved = resolved.clone();
                    async move {
                        use crate::file_manager::filesystem::FileSystem;
                        let backend =
                            crate::file_manager::filesystem::RemoteFileSystem::new(ssh_config);
                        backend
                            .metadata(&std::path::PathBuf::from(&resolved))
                            .is_ok()
                    }
                })
                .await;
            if !exists {
                log::warn!("Cmd+Click: remote path does not exist: {resolved:?}");
                return;
            }
            let _ = this.update(cx, |this, cx| {
                cx.emit(Event::OpenPath {
                    path: resolved,
                    line,
                    col,
                    ssh_config: Some(ssh_config),
                    terminal_cwd: this.current_remote_working_directory(cx),
                });
            });
        })
        .detach();
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    /// 生成用于 TabBar 的标签文本。
    /// 格式：
    /// - shell 在前台时：`shell_name: ~/shortened/cwd`
    /// - 有前台应用时：`process_name: ~/shortened/cwd`（若 cwd 获取不到则只显示进程名）
    pub fn tab_label(&self, cx: &App) -> String {
        let term = self.terminal.read(cx);

        // 远程终端：HostName - process: ~/cwd
        //
        // **判据不能只是 `term.is_remote()`。** 远端 core 的终端在本进程看来
        // 是 `TerminalType::Attached`（PTY 在远端 holder 里，本地只是挂接者），
        // `is_remote()` 恒为 false。只认 `is_remote()` 的话它会掉进下面的本地
        // 分支：本机没有 PTY fd、拿不到前台进程，`cwd` 也只能取到本机目录，
        // 两者都为空时就显示成 "Local Terminal"——重启 GUI 后远端标签变成
        // "Local Terminal" 就是这么来的。
        //
        // 只要这个视图带着 SSH 配置，它就是一台远程主机上的终端，与"谁持有
        // PTY""谁建立 SSH"无关。
        if term.is_remote() || self.ssh_config.is_some() {
            let host = self
                .ssh_config
                .as_ref()
                .map(|c| c.nickname.clone().unwrap_or_else(|| c.host.clone()))
                .unwrap_or_else(|| self.title().to_string());
            let process = term
                .remote_process_name()
                // GUI 重开后历史 OSC 不再重放，空闲标签的进程名由守护进程
                // 快照补（`apply_daemon_meta`）；它报 `None` 表示前台就是
                // 这个 shell，回落成 shell 名才能维持 `host · zsh` 的形态。
                .or_else(|| term.shell_name());
            let username = self.ssh_config.as_ref().map(|c| c.username.as_str());
            let cwd = self
                .current_remote_working_directory(cx)
                .map(|p| {
                    if let Some(user) = username {
                        let home_path = format!("/home/{}", user);
                        if p == home_path {
                            return "~".to_string();
                        }
                        let home_prefix = format!("{}/", home_path);
                        if let Some(rest) = p.strip_prefix(&home_prefix) {
                            return format!("~/{}", rest);
                        }
                    }
                    if p == "/home" { "/home".to_string() } else { p }
                })
                .unwrap_or_default();
            let mut parts = Vec::with_capacity(2);
            if let Some(proc) = process {
                parts.push(proc.to_string());
            }
            if !cwd.is_empty() {
                parts.push(cwd);
            }
            return if parts.is_empty() {
                host
            } else {
                format!("{} - {}", host, parts.join(": "))
            };
        }

        let process_name = term
            .foreground_process_name()
            .or_else(|| term.shell_name().map(|s| s.to_string()));

        // 优先走 current_local_working_directory：它认得 WSL（Linux 侧 cwd，
        // 见其文档），而这里的三段 fallback 全是 Windows 侧视角——WSL 标签页
        // 会落到 `process_cwd`，显示成 `/mnt/c/Users/...` 这种宿主路径。
        // 不在标签/拖拽路径同步起 lsof（由 do_check_tab_label_changed 后台预热）。
        let cwd = self.current_local_working_directory(cx);

        let cwd_display = cwd.as_ref().and_then(|p| {
            let path = p.to_string_lossy();
            let home = dirs::home_dir()?;
            let home_str = home.to_string_lossy();
            if path.starts_with(home_str.as_ref()) {
                Some(format!("~{}", &path[home_str.len()..]))
            } else {
                Some(path.to_string())
            }
        });

        match (process_name, cwd_display) {
            (Some(proc), Some(cwd)) => format!("{}: {}", proc, cwd),
            (Some(proc), None) => proc,
            (None, Some(cwd)) => cwd,
            (None, None) => "Local Terminal".to_string(),
        }
    }

    /// herdr 风格的标签两段式文本：`(名称, 目录)`。
    ///
    /// herdr 的 terminals-bar 把标签拆成「名字」与「所在目录」两段：名字用
    /// 主文字色、目录用弱化色，中间留一个 gap——一条标签同时回答「这是什么」
    /// 和「在哪儿」。deepterm 的 `tab_label` 把两者拼成一个字符串喂给旧版
    /// 单行标签，这里按同样的信息源拆开，名字仍是 `tab_label` 的前半段，
    /// 保证搜索/拖拽预览等旧调用点行为不变。
    ///
    /// 返回值里目录为空串表示没有可显示的目录（远程尚未上报、取不到 cwd），
    /// 调用方据此不画第二段。
    pub fn tab_title_parts(&self, cx: &App) -> (String, String) {
        let term = self.terminal.read(cx);

        // 与 [`Self::tab_label`] 同一个判据：远端 core 的终端是 `Attached`，
        // `is_remote()` 为 false，但它确实在远端主机上。只认 `is_remote()`
        // 会让重启后的远端标签显示成本地的 "Local Terminal"。
        if term.is_remote() || self.ssh_config.is_some() {
            let host = self
                .ssh_config
                .as_ref()
                .map(|c| c.nickname.clone().unwrap_or_else(|| c.host.clone()))
                .unwrap_or_else(|| self.title().to_string());
            let process = term
                .remote_process_name()
                // 同 `tab_label`：重启后空闲标签靠守护进程快照补 shell 名。
                .or_else(|| term.shell_name());
            let username = self.ssh_config.as_ref().map(|c| c.username.as_str());
            let cwd = self
                .current_remote_working_directory(cx)
                .map(|p| {
                    if let Some(user) = username {
                        let home_path = format!("/home/{}", user);
                        if p == home_path {
                            return "~".to_string();
                        }
                        let home_prefix = format!("{}/", home_path);
                        if let Some(rest) = p.strip_prefix(&home_prefix) {
                            return format!("~/{}", rest);
                        }
                    }
                    if p == "/home" { "/home".to_string() } else { p }
                })
                .unwrap_or_default();
            // 远程：名字段带上主机，目录段是远端 cwd。进程名在 herdr 里是
            // 程序方块的身份（图标已说明），这里只在没有进程名时退而用它。
            let name = match process {
                Some(proc) => format!("{} · {}", host, proc),
                None => host,
            };
            return (name, cwd);
        }

        let process_name = term
            .foreground_process_name()
            .or_else(|| term.shell_name().map(|s| s.to_string()));
        let cwd = self.current_local_working_directory(cx);
        let cwd_display = cwd.as_ref().and_then(|p| {
            let path = p.to_string_lossy();
            let home = dirs::home_dir()?;
            let home_str = home.to_string_lossy();
            if path.starts_with(home_str.as_ref()) {
                Some(format!("~{}", &path[home_str.len()..]))
            } else {
                Some(path.to_string())
            }
        });

        match (process_name, cwd_display) {
            (Some(proc), Some(cwd)) => (proc, cwd),
            (Some(proc), None) => (proc, String::new()),
            // 没有前台程序（shell 自己）：名字用 shell 名，目录单独一段。
            (None, Some(cwd)) => (term.shell_name().unwrap_or("Terminal").to_string(), cwd),
            (None, None) => ("Local Terminal".to_string(), String::new()),
        }
    }

    /// Tab 图标/状态点所需的 agent 快照：`(身份, 回合状态)`。
    ///
    /// 两者在同一个 `terminal.read` 里取出，保证不会读到「新身份配旧状态」的
    /// 撕裂帧——`AgentChanged` 的订阅方紧接着就要拿它去改 tab。
    ///
    /// 没有 agent 时身份为 `None`，状态回落 `AgentStatus::default()`（`Idle`）：
    /// 此时调用方应当忽略状态，只用 `None` 去把 tab 图标换回 OS 图标。
    /// 当前前台程序在 `crate::programs` 表里的外观（图标 / 方块色 / 名称）。
    ///
    /// 输入是**同一次探测**产出的 argv 与（可能的）agent 身份：
    ///
    /// - 本地终端：`Terminal::foreground_argv` 是 `tcgetpgrp` + `/proc` /
    ///   `sysctl` 拿到的前台进程命令行，`vim` / `node .../vite` 都能认出来；
    ///   shell 回到前台时 argv 为 `None`，直接按 shell 名解析。
    /// - 远程终端：没有本机进程可查，退回 SSH 上报的前台进程名
    ///   （[`Terminal::remote_process_name`]）与 shell 名。
    ///
    /// agent 身份优先：它是唯一知道「我到底是谁」的来源，进程名常被包装成
    /// `node` / `python`。这与 herdr 的 `programs::of(app, argv)` 同一套顺序。
    pub fn foreground_program(&self, cx: &App) -> crate::programs::Program {
        let term = self.terminal.read(cx);
        let own_argv = term.foreground_argv();
        // agent 身份优先，但**不能与前台程序自相矛盾**。
        //
        // `programs::of` 的第一步就是"agent 自报优先"，它直接返回、根本不看
        // argv。只要 `foreground_agent` 里残留着上一个 agent，图标就会停在
        // 那个 agent 上，而标签文字取自 argv、显示的是真正的前台程序——
        // "文字写 nvim、图标画 claude"。
        //
        // 判据与守护进程侧共用 [`CLIAgent::self_report_still_holds`]，两个
        // 进程边界不能各写一套；那段注释解释了为什么失效的身份必须丢弃。
        let agent = term
            .foreground_agent()
            .filter(|agent| agent.self_report_still_holds(own_argv));
        let app = agent.map(|agent| agent.slug());
        let remote = term.remote_process_name();
        let shell = term.shell_name();
        if own_argv.is_none()
            && let Some(name) = remote
        {
            // 远程：只有进程名，够查表了（`claude` / `vim` / `htop` …）。
            return crate::programs::of(app, &[name.to_string()]);
        }
        match own_argv {
            Some(argv) if !argv.is_empty() => crate::programs::of(app, argv),
            // 前台是 shell（没有前台程序）：按 shell 程序路径解析，
            // 让标签显示 `Shell` 的绿色终端方块而不是空图标。
            _ => crate::programs::of(
                app,
                &shell.map(str::to_string).into_iter().collect::<Vec<_>>(),
            ),
        }
    }

    pub fn agent_tab_state(&self, cx: &App) -> (Option<CLIAgent>, AgentStatus) {
        let term = self.terminal.read(cx);
        let agent = term.foreground_agent();
        // 状态**只认 agent 上报**（hook 事件驱动的 `agent_session`）。
        //
        // 没有 session 时返回 `Idle`（不画点），而不是拿"屏幕在滚字"去猜：
        // - herdr 的 `model.rs::status()` 也是这个语义——`a.word.as_deref()?`
        //   在 agent 没上报 `word` 时直接返回 `None`，不画任何点；
        // - 猜出来的点会在「只是普通命令输出」时误亮，反而比没有点更糟。
        //
        // 曾经的"输出推断"兜底是错的：`AGENT_STREAM_WINDOW` 是 800ms 的
        // **屏幕滚动**判据（给扫光动画用的），拿它当回合状态必然抖动——
        // agent 思考/等工具时整秒没有字节，点就会闪断。
        let status = term
            .agent_session()
            .map(|session| session.status)
            .unwrap_or_default();
        (agent, status)
    }

    /// 这个 tab 此刻是否在「滚字」：`Working` **且** 最近有 PTY 输出。
    ///
    /// 与 [`Self::agent_tab_state`] 的状态分开是有意的：状态来自 agent 上报的
    /// 回合事件，会被迟到的 `Stop`、甚至缺了回合结束映射的 agent 拖住
    /// 几十分钟；而这里只看屏幕最近有没有真的在动。tab 的扫光用它，
    /// 才不会在 agent 停下来以后继续转。
    pub fn agent_output_streaming(&self, cx: &App) -> bool {
        let term = self.terminal.read(cx);
        term.agent_session()
            .is_some_and(|session| session.status == AgentStatus::Working)
            && term.output_streaming(crate::terminal::AGENT_STREAM_WINDOW)
    }

    /// 把「正在输出」的上报状态与真实状态对齐，返回是否发生了变化。
    ///
    /// 高频路径（每个 PTY chunk 都会调）：只有边沿才发 `AgentChanged`。
    pub(super) fn sync_agent_streaming(&mut self, cx: &mut Context<Self>) -> bool {
        let streaming = self.agent_output_streaming(cx);
        if streaming == self.agent_streaming_reported {
            return false;
        }
        self.agent_streaming_reported = streaming;
        cx.emit(Event::AgentChanged);
        true
    }

    // ── Hook 安装引导 ──────────────────────────────────────────────────────

    /// 检测到 agent 之后，按需弹出「要不要装 hook」的提示框。
    ///
    /// # 为什么挂在这里而不是 `set_foreground_agent`
    ///
    /// `refresh_foreground_agent` 对**远程早退**（见其文档），所以只挂它会让
    /// SSH tab 永远不弹。而 `set_foreground_agent`（terminal.rs）是本地/远程
    /// 两条管线的唯一交汇点，但它属于 `Terminal`——`Terminal` 不该知道
    /// 「弹窗」与「询问历史」的存在。`AgentChanged` 事件已经把两者解耦好了：
    /// 无论哪条管线写入身份，都会经订阅走到这里。三处订阅都必须调用本方法，
    /// 漏掉任何一处，对应构造路径下就不弹。
    ///
    /// # 为什么读取「是否已装」要缓存
    ///
    /// `AgentChanged` 在 agent 干活时**每个工具调用**都会发一次，而判断是否已装
    /// 需要读配置文件（远程还要开 SFTP 会话）。不缓存会让热路径上反复读盘。
    /// 缓存的生命周期是「本视图」：用户在弹窗里点安装后会**立即清掉**缓存并
    /// 重新判定，所以不存在「装完还在弹」的问题。
    pub(super) fn maybe_prompt_hook_install(&mut self, cx: &mut Context<Self>) {
        let (agent, _) = self.agent_tab_state(cx);
        let Some(agent) = agent else {
            return;
        };

        // CodeBuddy 走纯解释弹窗：两个机制它都不支持（见 `agent::hooks` 的
        // 模块文档），写配置也不会有状态点。给它弹安装窗是在骗用户。
        if agent == CLIAgent::CodeBuddy {
            if self.hook_prompt_answered.insert(agent)
                && let Some(handle) = self.window_handle
            {
                let name = agent.display_name();
                let title = format!("{name} 暂不支持状态指示");
                let detail = format!(
                    "deepterm 可以读取 agent 上报的状态事件，但 {name} 的 hook 目前无法把这类事件发出来。\n\n这只是 {name} 的限制，不是你的配置问题——标签上仍会显示 {name} 的图标，只是不会有工作状态点。"
                );
                let clicked = handle.update(cx, |_, window, cx| {
                    window.prompt(
                        gpui::PromptLevel::Info,
                        &title,
                        Some(&detail),
                        &["知道了"],
                        cx,
                    )
                });
                if let Ok(receiver) = clicked {
                    cx.spawn(async move |_, _cx| {
                        let _ = receiver.await;
                    })
                    .detach();
                }
            }
            return;
        }

        // 其余 agent 静默：没有可装的机制，弹窗也无从下手。
        // 这张名单由 `INSTALLABLE_AGENTS` 说了算，不要在这里另写一份。
        if !crate::agent::hooks::INSTALLABLE_AGENTS.contains(&agent) {
            return;
        }

        // 已经问过：不再读配置、也不弹（本次进程内只问一次）。
        if self.hook_prompt_answered.contains(&agent) {
            return;
        }

        // 已查过：直接按结论决定弹不弹。
        if let Some(&installed) = self.hook_installed_checked.get(&agent) {
            self.prompt_hook_install_if_needed(agent, installed, cx);
            return;
        }

        // 还没查过：**异步**查。
        //
        // 远程判定要开 SFTP 会话（`with_cached_session` 在缓存未命中时同步
        // 连接），跑在 UI 线程上会把整个窗口卡住——而这条路径的触发源是
        // `AgentChanged`，agent 干活时每个工具调用都会发。
        if !self.hook_install_checks_in_flight.insert(agent) {
            return; // 已经有一发在飞，别重复派活
        }

        let config = self.ssh_config.clone();
        let home = dirs::home_dir();
        cx.spawn(async move |this, cx| {
            let installed = cx
                .background_executor()
                .spawn(async move {
                    read_installed_state_offline(agent, config.as_ref(), home.as_deref())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.hook_install_checks_in_flight.remove(&agent);
                this.hook_installed_checked.insert(agent, installed);
                this.prompt_hook_install_if_needed(agent, installed, cx);
            });
        })
        .detach();
    }

    /// 查完了：该弹就弹。`installed == true` 或已问过时什么都不做。
    fn prompt_hook_install_if_needed(
        &mut self,
        agent: CLIAgent,
        installed: bool,
        cx: &mut Context<Self>,
    ) {
        if !crate::agent::hooks::should_prompt_hook_install(
            Some(agent),
            self.hook_prompt_answered.contains(&agent),
            installed,
        ) {
            return;
        }

        // 系统弹窗必须拿得到窗口。`AgentChanged` 可能赶在首帧 render 之前到达，
        // 此时先跳过：「已问过」还没记，下一次事件（每个工具调用都会发）会重试。
        let Some(handle) = self.window_handle else {
            return;
        };
        // 先记「问过」再弹：系统弹窗没有 on_close 回调可记，且用户无论怎么关
        // 都不应在同一会话里被反复打扰。
        self.hook_prompt_answered.insert(agent);

        // 精简文案：一句话说清「装了能得到什么」，必要的后续步骤各一行。
        // 不再列文件清单——那是实现细节，用户关心的是效果。
        let Some(copy) = crate::agent::hooks::hook_install_copy(agent) else {
            return;
        };
        let mut detail = copy.blurb;
        if let Some(after) = copy.after_install {
            detail.push('\n');
            detail.push_str(&after);
        }

        let clicked = handle.update(cx, |_, window, cx| {
            window.prompt(
                gpui::PromptLevel::Info,
                &copy.title,
                Some(&detail),
                &["安装", "暂不"],
                cx,
            )
        });
        // 窗口可能已在关闭中（更新失败），那就不弹了。
        let Some(clicked) = clicked.ok() else { return };
        cx.spawn(async move |this, cx| {
            // macOS 上 Esc/关闭对应直接丢弃应答，两者都视为「暂不」。
            if clicked.await.ok() == Some(0) {
                // 装的是**本次弹窗对应的那个 agent**：弹窗是异步应答的，
                // 期间前台 agent 可能已经换了，不能等到这里再问一遍
                // `agent_tab_state`（那会装错人）。
                this.update(cx, |this, cx| this.install_hook_for(agent, cx))
                    .ok();
            }
        })
        .detach();
    }

    /// 用户点了「安装」：写 hook 脚本 + 合并进 agent 的配置文件。
    ///
    /// # 为什么是「写配置 + 明确告知需确认」而不是「装完就完事」
    ///
    /// CodeBuddy 与 Claude Code 都会在启动时**快照** hooks 配置，外部改动需要
    /// 用户在其面板里确认后才生效（CodeBuddy 官方文档：
    /// 「直接编辑设置文件中的 hooks 不会立即生效……需要在 `/hooks` 菜单中
    /// 审查才能应用更改」）。所以装完必须**明确告诉用户去确认**，否则用户会
    /// 以为没装上。
    ///
    /// # 两条路径
    ///
    /// - 本地：写 `~/.deepterm/hooks/claude-hook.sh`，再把 `~/.claude/settings.json`
    ///   原子替换（tmp + rename）。
    /// - 远程：同内容经 `cat > file` 写到远端家目录，权限用 `chmod`。
    ///
    /// **合并而非覆盖**：`plan_install` 保证了这一点（见其文档）——本机
    /// `~/.claude/settings.json` 里就有 Otty 装的 hook，覆盖会毁掉别人的集成。
    ///
    /// `agent` 由调用方给出（弹窗的应答是异步的，装时必须用**弹窗当时**的
    /// 那个 agent，不能在这里重新读前台——期间前台可能已经换了，那会装错人）。
    fn install_hook_for(&mut self, agent: CLIAgent, cx: &mut Context<Self>) {
        let result = if let Some(config) = self.ssh_config.clone() {
            self.install_bridge_for_agent(agent, Some(&config))
        } else {
            self.install_bridge_for_agent(agent, None)
        };

        match result {
            Ok(()) => {
                // 装完清缓存：否则 `hook_installed_checked` 会一直说「没装」，
                // 用户下次开终端又被问一遍。
                self.hook_installed_checked.clear();
                let message = match (agent, self.ssh_config.is_some()) {
                    // Claude 需要用户在 /hooks 里确认一次才生效（见上面文档）。
                    (CLIAgent::Claude, true) => {
                        "已在远程主机写入 hook 配置。请在 Claude Code 中运行 /hooks 确认后生效"
                            .to_string()
                    }
                    (CLIAgent::Claude, false) => {
                        "已写入 hook 配置。请在 Claude Code 中运行 /hooks 确认后生效".to_string()
                    }
                    // opencode / pi 是插件，重启 agent 后自然加载，没有确认步骤。
                    (other, true) => format!(
                        "已在远程主机写入 {} 状态集成。重启 {} 后生效",
                        other.display_name(),
                        other.display_name()
                    ),
                    (other, false) => format!(
                        "已写入 {} 状态集成。重启 {} 后生效",
                        other.display_name(),
                        other.display_name()
                    ),
                };
                self.notify_hook_install(
                    message,
                    crate::components::notification::NotificationKind::Success,
                    cx,
                );
            }
            Err(err) => {
                self.notify_hook_install(
                    format!("写入失败：{err}"),
                    crate::components::notification::NotificationKind::Error,
                    cx,
                );
            }
        }
    }

    /// 按 agent 分派安装：Claude 走 settings.json 合并，其余走计划文件。
    fn install_bridge_for_agent(
        &self,
        agent: CLIAgent,
        remote: Option<&crate::ssh::SshConnectionConfig>,
    ) -> Result<(), String> {
        match agent {
            CLIAgent::Claude => match remote {
                Some(config) => self.install_claude_hook_remote(config),
                None => self.install_claude_hook_local(),
            },
            other => {
                let plan = crate::agent::hooks::hook_install_plan(other)
                    .ok_or_else(|| format!("{} 暂无可安装的上报机制", other.display_name()))?;
                self.write_plan_file(agent, &plan, remote)
            }
        }
    }

    /// 把一份 [`crate::agent::hooks::HookInstallPlan`] 写到本地或远端。
    ///
    /// 共享 JSON/TOML 只替换 deepterm handler，独占插件文件整体更新。
    /// 两条路径都会先写**上报脚本**（[`hooks::agent_report_script`]）——
    /// hook 命令全部指向它，它是纯 shell，远端因此不需要任何 deepterm
    /// 二进制（旧的「远端必须有 deepterm」就绪探测已随此删除）。
    fn write_plan_file(
        &self,
        agent: CLIAgent,
        plan: &crate::agent::hooks::HookInstallPlan,
        remote: Option<&crate::ssh::SshConnectionConfig>,
    ) -> Result<(), String> {
        let Some(config) = remote else {
            // 本地：`atomic_write` 会自动建父目录。
            let home = dirs::home_dir().ok_or_else(|| "找不到用户主目录".to_string())?;
            self.write_reporter_script_local(&home)?;
            let path = crate::agent::hooks::local_bridge_path(agent, &home, plan.rel_path);
            let existing = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(format!("读取 {} 失败：{e}", path.display())),
            };
            let content = crate::agent::hooks::merge_bridge_config(agent, plan, &existing)?;
            // 顺序刻意如此：**先开特性、后落盘**。反过来（先写 hooks.json
            // 再开特性）一旦开特性失败，`bridge_installed` 只看文件内容，
            // 会判定「装好了」——用户再也不会被引导，状态点却永远不亮。
            // 现在失败则文件里没有我们的条目，下次 agent 活动会重新引导。
            if agent == CLIAgent::Codex {
                self.enable_codex_hooks_local(&home)?;
            }
            crate::utils::fs_atomic::atomic_write(&path, content.as_bytes())
                .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
            return Ok(());
        };

        // 脚本和配置写完即完成安装：上报通路就是那个 shell 脚本本身，
        // 不再依赖远端有任何二进制，也就没有「就绪探测」这一步了。
        let parent = std::path::Path::new(plan.rel_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        crate::ssh::sftp_fs::with_cached_session(config, |session| {
            self.write_reporter_script_remote(session)?;
            let read = session.execute_command_bytes(&format!("if [ -e \"$HOME/{}\" ]; then cat \"$HOME/{}\"; fi", plan.rel_path, plan.rel_path), 10)?;
            if !read.success() { anyhow::bail!("读取远端配置失败：{}", read.stderr); }
            let content = crate::agent::hooks::merge_bridge_config(agent, plan, &read.stdout).map_err(anyhow::Error::msg)?;
            // 与本地同一条顺序理由：先开特性，失败就还没落盘，下次会重新引导。
            if agent == CLIAgent::Codex {
                let enabled = session
                    .execute_command_bytes(&crate::agent::hooks::codex_enable_hooks_command(), 15)?;
                if !enabled.success() {
                    anyhow::bail!(
                        "启用远端 Codex hooks 失败（已在 PATH 中补入 ~/.local/bin 等用户目录，请确认远端装了 codex）：{}",
                        enabled.stderr.trim()
                    );
                }
            }
            let write = format!(
                "mkdir -p \"$HOME/{parent}\" && printf %s {} > \"$HOME/{}.deepterm-tmp\" && mv \"$HOME/{}.deepterm-tmp\" \"$HOME/{}\"",
                crate::utils::shell::shell_quote_single(&content), plan.rel_path, plan.rel_path, plan.rel_path
            );
            let written = session.execute_command_bytes(&write, 15)?;
            if !written.success() { anyhow::bail!("远端写入失败：{}", written.stderr); }
            Ok(())
        })
        .map_err(|e| format!("远程写入失败：{e}"))?;
        Ok(())
    }

    /// 本地启用 Codex 的 `hooks` 特性。
    ///
    /// # 为什么要自己拼 `PATH`
    ///
    /// `Command::new("codex")` 不走 shell。`default_terminal_env` 给出的
    /// `PATH` 是「系统目录 + Homebrew」，不含用户级可执行目录；Codex 的
    /// standalone 安装器把二进制装在 `~/.local/bin`（`~/.codex/packages/
    /// standalone/current/bin/codex` 的软链），那种装法下直接 `NotFound`，
    /// 安装在写 `hooks.json` 之前就失败。远端同因（见
    /// [`crate::agent::hooks::codex_enable_hooks_command`]），所以两边共用
    /// 同一份目录表。
    ///
    /// 找不到 `codex` 时报错而不是静默跳过：跳过会留下「hook 装好了但
    /// 特性没开」的半装状态，用户看到的是状态点永远不亮。
    fn enable_codex_hooks_local(&self, home: &std::path::Path) -> Result<(), String> {
        let mut env = crate::terminal::mappings::default_terminal_env();
        // 与语言服务器、git 走同一条拼装（`local_spawn_path_for`）：用户级
        // 目录（standalone / cargo / npm 装法）+ 系统与 Homebrew 表
        // （Finder 启动时本进程的 PATH 只有 launchd 那几个目录，Homebrew 的
        // codex 全靠它）。本进程自己的 PATH 已在 `system_search_path()` 的
        // 第一段里，不重复拼。
        env.insert(
            "PATH".to_string(),
            crate::utils::path::local_spawn_path_for(
                home,
                crate::utils::path::system_search_path(),
            ),
        );

        let output = crate::utils::console::hidden_command("codex")
            .args(["features", "enable", "hooks"])
            .envs(env)
            .output()
            .map_err(|e| format!("无法启用 Codex hooks（找不到 codex？）：{e}"))?;
        if !output.status.success() {
            return Err(format!(
                "启用 Codex hooks 失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    /// 把上报脚本写到本地 `$HOME` 下。
    ///
    /// 可执行位必须每次都设：`atomic_write` 走「写临时文件 + rename」，
    /// 每次装出来都是一个新文件，别指望上次的权限还在。
    fn write_reporter_script_local(&self, home: &std::path::Path) -> Result<(), String> {
        use crate::agent::hooks::{REPORTER_REL_PATH, agent_report_script};

        let path = home.join(REPORTER_REL_PATH);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
        crate::utils::fs_atomic::atomic_write(&path, agent_report_script().as_bytes())
            .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置可执行权限失败：{e}"))?;
        }
        Ok(())
    }

    /// 把上报脚本写到远端 `$HOME` 下（chmod 755 在 mv 之前做，rename 保留权限）。
    fn write_reporter_script_remote(
        &self,
        session: &mut crate::ssh::sftp_fs::BlockingSftpSession,
    ) -> anyhow::Result<()> {
        use crate::agent::hooks::{HOOK_SCRIPT_REL_DIR, REPORTER_REL_PATH, agent_report_script};
        use crate::utils::shell::shell_quote_single;

        let script = agent_report_script();
        let write = format!(
            "mkdir -p \"$HOME/{HOOK_SCRIPT_REL_DIR}\" && printf %s {} > \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" \
             && chmod 755 \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" && mv \"$HOME/{REPORTER_REL_PATH}.deepterm-tmp\" \"$HOME/{REPORTER_REL_PATH}\"",
            shell_quote_single(&script)
        );
        let written = session.execute_command_bytes(&write, 15)?;
        if !written.success() {
            anyhow::bail!("远端写入上报脚本失败：{}", written.stderr);
        }
        Ok(())
    }

    /// 本地安装。
    fn install_claude_hook_local(&self) -> Result<(), String> {
        use crate::agent::hooks;
        use crate::utils::fs_atomic::atomic_write;

        let home = dirs::home_dir().ok_or_else(|| "找不到用户主目录".to_string())?;

        // 1. hook 脚本。权限 0755：Claude Code 会直接执行它。
        let script_path = home
            .join(hooks::HOOK_SCRIPT_REL_DIR)
            .join(hooks::HOOK_SCRIPT_FILE_NAME);
        if let Some(parent) = script_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
        std::fs::write(&script_path, hooks::hook_script())
            .map_err(|e| format!("写入 {} 失败：{e}", script_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置可执行权限失败：{e}"))?;
        }

        // 2. 合并进 settings.json。读不到就当作空 JSON——那正是首次安装。
        //
        // 路径必须经 `local_bridge_path` 换算，与「是否已装」的读取侧（
        // `read_installed_state`）同源：否则设了 `CLAUDE_CONFIG_DIR` 的用户会
        // 写进 `$HOME/.claude/`、读却看 `$CLAUDE_CONFIG_DIR`（或反之），
        // 表现为「装完还在反复引导」。
        let settings_path =
            hooks::local_bridge_path(CLIAgent::Claude, &home, hooks::SETTINGS_REL_PATH);
        let existing = std::fs::read(&settings_path).unwrap_or_else(|_| b"{}".to_vec());
        let planned = hooks::plan_install(&existing).map_err(|e| match e {
            hooks::HookPlanError::Unparsable => format!(
                "{} 不是合法 JSON，为避免写坏你的配置已中止",
                settings_path.display()
            ),
            hooks::HookPlanError::NotAnObject => format!(
                "{} 的顶层或 hooks 字段不是对象，已中止",
                settings_path.display()
            ),
        })?;
        atomic_write(&settings_path, &planned)
            .map_err(|e| format!("写入 {} 失败：{e}", settings_path.display()))?;
        Ok(())
    }
    /// 远程安装：同内容写到远端家目录。
    fn install_claude_hook_remote(
        &self,
        config: &crate::ssh::SshConnectionConfig,
    ) -> Result<(), String> {
        use crate::agent::hooks;
        use crate::utils::shell::shell_quote_single;

        let script_rel = format!(
            "{}/{}",
            hooks::HOOK_SCRIPT_REL_DIR,
            hooks::HOOK_SCRIPT_FILE_NAME
        );
        let script = hooks::hook_script();
        let settings_rel = hooks::SETTINGS_REL_PATH;

        crate::ssh::sftp_fs::with_cached_session(config, |session| {
            // 先确保目录存在（`~/.deepterm/hooks`；`~/.claude` 可能也没有）。
            let mkdir = format!(
                "mkdir -p \"$HOME/{}\" \"$HOME/{}\"",
                hooks::HOOK_SCRIPT_REL_DIR,
                ".claude"
            );
            session.execute_command_bytes(&mkdir, 10)?;

            // 写脚本：整体做单引号转义，避免内容里的引号/反斜杠被 shell 解释。
            let write_script = format!(
                "printf %s {} > \"$HOME/{script_rel}\" && chmod 755 \"$HOME/{script_rel}\"",
                shell_quote_single(&script)
            );
            session.execute_command_bytes(&write_script, 15)?;

            // 读回远端现有配置（可能是空），在本地合并后再整体写回。
            let read_settings = format!("cat \"$HOME/{settings_rel}\" 2>/dev/null || true");
            let existing = session
                .execute_command_bytes(&read_settings, 10)
                .map(|out| out.stdout)
                .unwrap_or_default();
            let existing = if existing.iter().all(|b| b.is_ascii_whitespace()) {
                b"{}".to_vec()
            } else {
                existing
            };
            let planned = hooks::plan_install(&existing)
                .map_err(|e| anyhow::anyhow!("远端配置无法解析（{e:?}），已中止以免写坏"))?;

            // 原子替换：先写 tmp 再 mv，避免中途失败把用户配置截断。
            let planned_str = String::from_utf8(planned)
                .map_err(|_| anyhow::anyhow!("合并结果不是合法 UTF-8"))?;
            let write_settings = format!(
                "printf %s {} > \"$HOME/{settings_rel}.tmp\" && mv \"$HOME/{settings_rel}.tmp\" \"$HOME/{settings_rel}\"",
                shell_quote_single(&planned_str)
            );
            session.execute_command_bytes(&write_settings, 15)?;
            Ok(())
        })
        .map_err(|e| format!("{e:#}"))
    }

    /// attach 成功后轮询该机器的端口转发状态，把最终结果弹成 toast。
    ///
    /// 隧道建立与终端 attach 解耦，因此这里只能轮询：守护进程不会为了
    /// 一条提示再开推送通道。最多等 10 秒；`pending` 之外的状态（含
    /// `none`）就停。RPC 失败同样停止——机器刚被删除或守护进程重启时
    /// 继续重试只会刷日志。
    pub(super) fn poll_port_forward_report(&mut self, machine: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..40 {
                let name = machine.clone();
                let report = cx
                    .background_executor()
                    .spawn(async move { crate::daemon::session::machine_port_forward(&name) })
                    .await;
                let Ok(report) = report else {
                    return;
                };
                match report["state"].as_str().unwrap_or("none") {
                    "pending" => {}
                    "none" => return,
                    _ => {
                        let _ = this.update(cx, |this, cx| {
                            this.notify_port_forward_report(&report, cx);
                        });
                        return;
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        })
        .detach();
    }

    /// 把守护进程回报的转发状态翻成一条 toast。
    ///
    /// 纯复用 / 纯接手没有消息，不打扰用户；冲突（同主机两个条目把同一个
    /// 远端端口映射到不同目标）作为警告附在消息后面。
    fn notify_port_forward_report(&mut self, report: &serde_json::Value, cx: &mut Context<Self>) {
        use crate::components::notification::NotificationKind;

        let state = report["state"].as_str().unwrap_or("none");
        let message = report["message"].as_str().unwrap_or_default();
        let warnings: Vec<&str> = report["warnings"]
            .as_array()
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        if message.is_empty() && warnings.is_empty() {
            return;
        }

        let kind = match state {
            "failed" | "partial" => NotificationKind::Error,
            _ if !warnings.is_empty() => NotificationKind::Warning,
            _ => NotificationKind::Success,
        };
        let text = if warnings.is_empty() {
            message.to_string()
        } else if message.is_empty() {
            warnings.join("；")
        } else {
            format!("{message}；注意：{}", warnings.join("；"))
        };
        // 纯成功无需弹窗（静默完成）；只有失败/部分失败/警告才提示用户。
        if kind == NotificationKind::Success {
            return;
        }
        self.show_terminal_toast("端口转发".to_string(), text, kind, cx);
    }

    /// 端口转发结果到达：弹一条 toast。
    ///
    /// 与 [`Self::notify_hook_install`] 共用同一套 toast 字段（本视图没有窗口引用，
    /// 走宿主 `show_notification` 需要额外加一条 Event 转发链路）。
    pub(super) fn notify_port_forward(&mut self, cx: &mut Context<Self>) {
        let Some(status) = self.terminal.read(cx).port_forward_status().cloned() else {
            return;
        };
        if status.ok {
            // 成功静默；失败才提示。
            return;
        }
        let kind = crate::components::notification::NotificationKind::Error;
        self.show_terminal_toast("端口转发".to_string(), status.message, kind, cx);
    }

    /// 在终端上弹一条 Toast 反馈安装结果。
    ///
    /// 复用本视图已有的 toast（`toast_message` 是错误型的、`info_toast` 是信息型，
    /// 见字段定义），而不是去够宿主窗口的 `show_notification`：`TerminalView`
    /// 没有窗口引用，为这一条提示加一条 `Event` 转发链路得不偿失。
    ///
    /// 成功走 `info_toast`，失败走 `toast_message`——后者在渲染里是警示色，
    /// 用户一眼能看出「配置没写成」这件事需要处理。
    fn notify_hook_install(
        &mut self,
        message: String,
        kind: crate::components::notification::NotificationKind,
        cx: &mut Context<Self>,
    ) {
        self.show_terminal_toast("Hook 安装".to_string(), message, kind, cx);
    }

    /// 通用 Toast：`toast_message` 是错误型（警示色），`info_toast` 是信息型
    /// （带标题）。见 [`Self::notify_hook_install`] 对「为什么不用宿主通知」的说明。
    fn show_terminal_toast(
        &mut self,
        title: String,
        message: String,
        kind: crate::components::notification::NotificationKind,
        cx: &mut Context<Self>,
    ) {
        use crate::components::notification::NotificationKind;
        match kind {
            NotificationKind::Error => {
                self.toast_message = Some((title, message));
                self.toast_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(6)).await;
                    this.update(cx, |this, cx| {
                        this.toast_message = None;
                        this.toast_hide_task = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
            _ => {
                self.info_toast = Some((title, message));
                self.info_toast_hide_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(8)).await;
                    this.update(cx, |this, cx| {
                        this.info_toast = None;
                        this.info_toast_hide_task = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
        cx.notify();
    }

    /// 检查 tab 标签是否发生变化，带防抖：首次立即计算，后续快速调用在间隔内只触发一次。
    pub(super) fn check_tab_label_changed(&mut self, cx: &mut Context<Self>) {
        if self.tab_label_debounce_task.is_none() {
            self.do_check_tab_label_changed(cx);
            self.tab_label_debounce_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(TAB_LABEL_DEBOUNCE_DELAY)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.tab_label_debounce_task = None;
                    if this.tab_label_pending {
                        this.tab_label_pending = false;
                        this.do_check_tab_label_changed(cx);
                    }
                });
            }));
            return;
        }
        self.tab_label_pending = true;
    }

    fn do_check_tab_label_changed(&mut self, cx: &mut Context<Self>) {
        // 先后台刷新进程 cwd 缓存（防抖后低频），标签计算只读缓存
        self.local_process_cwd(cx);
        // 同理刷新前台 agent（检测结果经 `apply_detected_agent` 落到 `Terminal`，
        // 有变化时由 `Terminal::Event::AgentChanged` 一路发到 tab 图标/状态点）
        self.refresh_foreground_agent(cx);
        let current = self.tab_label(cx);
        if self.last_tab_label.as_deref() != Some(&current) {
            self.last_tab_label = Some(current);
            cx.emit(Event::TitleChanged);
        }
    }

}
