//! Ex 命令执行引擎（`:w`/`:q`/`:e`/`:s`/`:!`/`:sort`/`:j`/`:set` 等）。
//!
//! 从单体 `editor.rs` 拆分出的独立子模块，通过 `#[path = "ex_exec.rs"] mod ex_exec;` 挂载，
//! 保持 `Editor` 私有字段访问零开销并显著降低 `editor.rs` 单文件体积。

use super::*;

impl Editor {
    /// 执行 `:` 命令。返回 `Close` 时面板关闭，`Message` 时保留面板显示结果。
    pub(crate) fn execute_ex_command(
        &mut self,
        input: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ex_command::ExOutcome, String> {
        let command = ex_command::parse(input)?;
        self.execute_parsed_command(command, None, window, cx)
    }

    fn execute_parsed_command(
        &mut self,
        mut command: ex_command::ExCommand,
        forced_row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ex_command::ExOutcome, String> {
        if let Some(row) = forced_row {
            command.range = Some((
                ex_command::LineExpr::Number(row.saturating_add(1)),
                ex_command::LineExpr::Number(row.saturating_add(1)),
            ));
        }
        let Some(editor) = self.active_text_editor(cx) else {
            return Err("当前没有可编辑的文本标签".into());
        };

        if command.is_goto() {
            let Some((expr, _)) = command.range else {
                return Ok(ex_command::ExOutcome::Close);
            };
            let row = self.ex_resolve_line(expr, false, &editor, cx)?;
            ex_goto_row(&editor, row, cx);
            return Ok(ex_command::ExOutcome::Close);
        }

        match command.name.as_str() {
            "w" => {
                self.ex_save_active(cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "wq" | "x" => {
                self.ex_save_and_close(cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "q" => {
                self.ex_close_active(command.bang, window, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "e" => {
                self.ex_reload_active(command.bang, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "bn" | "tabn" => {
                self.ex_cycle_tab(1, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "bp" | "tabp" => {
                self.ex_cycle_tab(-1, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "noh" => {
                self.ex_clear_search(window, cx);
                Ok(ex_command::ExOutcome::Close)
            }
            "d" => {
                let (start, end) = self.ex_default_range(&command, &editor, true, false, cx)?;
                self.ex_delete_lines(&editor, start, end, window, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "y" => {
                let (start, end) = self.ex_default_range(&command, &editor, true, false, cx)?;
                self.ex_yank_lines(&editor, start, end, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "j" => {
                let (start, end) = self.ex_default_range(&command, &editor, true, true, cx)?;
                self.ex_join_lines(&editor, start, end, window, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "s" => {
                let (start, end) = self.ex_default_range(&command, &editor, true, false, cx)?;
                self.ex_substitute(&editor, start, end, &command.args, window, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "sort" => {
                let (start, end) = self.ex_default_range(&command, &editor, false, false, cx)?;
                self.ex_sort_lines(&editor, start, end, window, cx)?;
                Ok(ex_command::ExOutcome::Close)
            }
            "normal" | "norm" => {
                let keys = command.args.trim().to_string();
                if keys.is_empty() {
                    return Err(":normal 缺少要执行的按键".into());
                }
                let rows = if command.range.is_some() {
                    let (start, end) = self.ex_default_range(&command, &editor, true, false, cx)?;
                    Some((start..=end).collect())
                } else {
                    None
                };
                Ok(ex_command::ExOutcome::Normal { keys, rows })
            }
            "g" | "v" | "global" => self.ex_global(&command, &editor, window, cx),
            "!" => self.ex_shell(&command, &editor, window, cx),
            "set" => self.ex_set(&command.args, window, cx),
            "marks" => Ok(ex_command::ExOutcome::Message(
                self.ex_marks_message(&editor, cx),
            )),
            "registers" => Ok(ex_command::ExOutcome::Message(ex_registers_message(cx))),
            "" => Ok(ex_command::ExOutcome::Close),
            other => Err(format!("未实现的命令：:{other}")),
        }
    }

    // ==================== Ex 命令执行辅助 ====================

    fn ex_resolve_line(
        &self,
        expr: ex_command::LineExpr,
        end: bool,
        editor: &Entity<InputState>,
        cx: &App,
    ) -> Result<usize, String> {
        let state = editor.read(cx);
        let text = state.text();
        let last = text.lines_len().saturating_sub(1);
        let row = match expr {
            ex_command::LineExpr::Current => text.offset_to_point(state.cursor()).row,
            ex_command::LineExpr::Last => last,
            ex_command::LineExpr::Number(number) => number.saturating_sub(1),
            ex_command::LineExpr::Mark('<') | ex_command::LineExpr::Mark('>') => {
                // Visual 命令 `:'<,'>`：取当前可视选区两端所在行。
                // 面板打开不会清掉 InputState 的选区，所以执行时仍可读到。
                let start_row = text
                    .offset_to_point(state.selected_range.start.min(text.len()))
                    .row;
                let mut end_row = text
                    .offset_to_point(state.selected_range.end.min(text.len()))
                    .row;
                if end_row > start_row
                    && text.line_start_offset(end_row) == state.selected_range.end
                {
                    end_row = end_row.saturating_sub(1);
                }
                if matches!(expr, ex_command::LineExpr::Mark('<')) {
                    start_row
                } else {
                    end_row
                }
            }
            ex_command::LineExpr::Mark(name) => {
                let offset = crate::editor::vim::Marks::global(cx)
                    .get(name)
                    .ok_or_else(|| format!("标记 {name} 未设置"))?;
                text.offset_to_point(offset.min(text.len())).row
            }
            ex_command::LineExpr::All => {
                if end {
                    last
                } else {
                    0
                }
            }
        };
        Ok(row.min(last))
    }

    fn ex_default_range(
        &self,
        command: &ex_command::ExCommand,
        editor: &Entity<InputState>,
        default_current: bool,
        default_join: bool,
        cx: &App,
    ) -> Result<(usize, usize), String> {
        let (start, end) = if let Some((start_expr, end_expr)) = command.range {
            (
                self.ex_resolve_line(start_expr, false, editor, cx)?,
                self.ex_resolve_line(end_expr, true, editor, cx)?,
            )
        } else if default_join {
            let state = editor.read(cx);
            let current = state.text().offset_to_point(state.cursor()).row;
            (current, current.saturating_add(1))
        } else if default_current {
            let state = editor.read(cx);
            let current = state.text().offset_to_point(state.cursor()).row;
            (current, current)
        } else {
            let state = editor.read(cx);
            (0, state.text().lines_len().saturating_sub(1))
        };
        let last = editor.read(cx).text().lines_len().saturating_sub(1);
        let start = start.min(last);
        let end = end.min(last);
        if start > end {
            return Err("范围起点在终点之后".into());
        }
        Ok((start, end))
    }

    fn ex_save_active(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(id) = self.active_file_id.clone() else {
            return Err("当前没有打开的文件".into());
        };
        let Some(file) = self.open_files.iter().find(|f| f.id == id) else {
            return Err("当前文件不存在".into());
        };
        if file.read_only {
            return Err("文件是只读的".into());
        }
        self.save_active_file(cx);
        Ok(())
    }

    fn ex_save_and_close(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(id) = self.active_file_id.clone() else {
            return Err("当前没有打开的文件".into());
        };
        let Some(index) = self
            .open_files
            .iter()
            .position(|f| f.id.as_ref() == id.as_ref())
        else {
            return Err("当前文件不存在".into());
        };
        if self.open_files[index].read_only {
            return Err("文件是只读的".into());
        }
        if self.file_is_dirty(&self.open_files[index], cx) {
            self.save_file_by_id(&id, cx, true);
        } else {
            self.close_file_direct(&id, cx);
        }
        Ok(())
    }

    fn ex_close_active(
        &mut self,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(id) = self.active_file_id.clone() else {
            return Err("当前没有打开的文件".into());
        };
        if force {
            self.close_file_direct(&id, cx);
        } else {
            self.close_file(&id, window, cx);
        }
        Ok(())
    }

    fn ex_cycle_tab(&mut self, delta: isize, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(active) = self.active_file_id.clone() else {
            return Err("当前没有打开的文件".into());
        };
        let len = self.open_files.len();
        if len < 2 {
            return Ok(());
        }
        let Some(index) = self.open_files.iter().position(|f| f.id == active) else {
            return Err("当前文件不存在".into());
        };
        let next = (index as isize + delta).rem_euclid(len as isize) as usize;
        let id = self.open_files[next].id.to_string();
        self.switch_to_file(&id, cx);
        Ok(())
    }

    fn ex_reload_active(&mut self, force: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(id) = self.active_file_id.clone() else {
            return Err("当前没有打开的文件".into());
        };
        let Some(index) = self
            .open_files
            .iter()
            .position(|f| f.id.as_ref() == id.as_ref())
        else {
            return Err("当前文件不存在".into());
        };
        if self.open_files[index].log().is_some() || self.open_files[index].problems().is_some() {
            return Err("该标签没有可重新加载的文件".into());
        }
        if !force && self.file_is_dirty(&self.open_files[index], cx) {
            return Err("有未保存的修改，使用 :e! 强制重新加载".into());
        }
        let path = self.open_files[index].path.clone();
        let ssh_config = self.open_files[index].ssh_config.clone();
        let task = cx.background_spawn(async move {
            // 统一复用 load_remote_text / load_local_text，确保 20MB 大小上限与二进制检查生效
            let loaded = if let Some(config) = ssh_config.as_ref() {
                load_remote_text(config, &path)?
            } else {
                load_local_text(Path::new(&path))?
            };
            Ok::<_, String>((loaded.text, loaded.encoding))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| match result {
                Ok((content, encoding)) => {
                    this.apply_reloaded_content(id.as_ref(), content, encoding, cx);
                }
                Err(error) => {
                    this.show_notification(error, NotificationKind::Warning, cx);
                }
            })
            .ok();
        })
        .detach();
        Ok(())
    }

    fn apply_reloaded_content(
        &mut self,
        id: &str,
        content: String,
        encoding: crate::editor::encoding::FileEncoding,
        cx: &mut Context<Self>,
    ) {
        self.flush_all_live_shadows(cx);
        let Some(file) = self.open_files.iter().find(|f| f.id.as_ref() == id) else {
            return;
        };
        let path = file.path.clone();
        let ids: Vec<SharedString> = self
            .open_files
            .iter()
            .filter(|f| f.path == path)
            .map(|f| f.id.clone())
            .collect();
        for id in ids {
            let Some(file) = self.open_files.iter_mut().find(|f| f.id == id) else {
                continue;
            };
            file.original_content = content.clone();
            file.encoding = encoding;
            file.remote_stamp = None;
            file.dirty = false;
            file.pending_reload = false;
            let tab_id = id.clone();
            self.tab_bar.update(cx, |tab_bar, cx| {
                tab_bar.modify_tab(tab_id.as_ref(), |tab| tab.is_modified = false, cx);
            });
            let editor_state = file.editor_state.clone();
            editor_state.update(cx, |state, cx| {
                state.set_text(content.clone(), cx);
            });
            if let Some(live) = file.live().cloned() {
                live.update(cx, |view, cx| view.set_text(&content, cx));
            }
        }
        #[cfg(not(test))]
        {
            let cleanup_path = path.clone();
            cx.background_executor()
                .spawn(async move {
                    crate::editor::backup::BackupStore::default_store()
                        .remove_backup(&cleanup_path);
                })
                .detach();
        }
        cx.notify();
    }

    fn ex_delete_lines(
        &mut self,
        editor: &Entity<InputState>,
        start: usize,
        end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (range, yanked) = {
            let state = editor.read(cx);
            let range = ex_line_byte_range(state.text(), start, end);
            let yanked = state.text().slice(range.clone()).to_string();
            (range, yanked)
        };
        cx.update_global::<crate::editor::vim::Registers, _>(|registers, cx| {
            registers.record_delete(&yanked, true, None, cx);
        });
        ex_replace_range(editor, range.clone(), "", range.start, window, cx);
        Ok(())
    }

    fn ex_yank_lines(
        &mut self,
        editor: &Entity<InputState>,
        start: usize,
        end: usize,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (range, yanked) = {
            let state = editor.read(cx);
            let range = ex_line_byte_range(state.text(), start, end);
            let yanked = state.text().slice(range.clone()).to_string();
            (range, yanked)
        };
        cx.update_global::<crate::editor::vim::Registers, _>(|registers, cx| {
            registers.record_yank(&yanked, None, cx);
        });
        editor.update(cx, |state, cx| {
            let pos = range.start.min(state.text().len());
            state.selected_range = (pos..pos).into();
            state.scroll_to_center(pos, cx);
            cx.notify();
        });
        Ok(())
    }

    fn ex_join_lines(
        &mut self,
        editor: &Entity<InputState>,
        start: usize,
        mut end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let state = editor.read(cx);
        let text = state.text();
        let last = text.lines_len().saturating_sub(1);
        if start == end {
            if start >= last {
                return Err("没有下一行可连接".into());
            }
            end = start + 1;
        }
        let rows: Vec<String> = (start..=end)
            .map(|row| text.line(row, ropey::LineType::LF).to_string())
            .collect();
        let range = ex_line_byte_range(text, start, end);
        let trailing_newline = range.end > range.start
            && text.get_byte(range.end - 1) == Some(b'\n');
        let separator = if rope_uses_crlf(text) {
            "\r\n"
        } else {
            "\n"
        };
        let mut joined = String::new();
        for (index, line) in rows.iter().enumerate() {
            let content = line.trim_end_matches(['\r', '\n']);
            if index == 0 {
                joined.push_str(content);
            } else {
                let content = content.trim_start();
                if !content.is_empty() {
                    if !joined.ends_with(' ') {
                        joined.push(' ');
                    }
                    joined.push_str(content);
                }
            }
        }
        if trailing_newline {
            joined.push_str(separator);
        }
        ex_replace_range(editor, range.clone(), &joined, range.start, window, cx);
        Ok(())
    }

    fn ex_sort_lines(
        &mut self,
        editor: &Entity<InputState>,
        start: usize,
        end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (range, mut rows, trailing_newline, separator) = {
            let state = editor.read(cx);
            let text = state.text();
            let rows: Vec<String> = (start..=end)
                .map(|row| {
                    text.line(row, ropey::LineType::LF)
                        .to_string()
                        .trim_end_matches(['\r', '\n'])
                        .to_string()
                })
                .collect();
            let range = ex_line_byte_range(text, start, end);
            let trailing = range.end > range.start
                && text.get_byte(range.end - 1) == Some(b'\n');
            let separator = if rope_uses_crlf(text) {
                "\r\n"
            } else {
                "\n"
            };
            (range, rows, trailing, separator)
        };
        rows.sort();
        let mut sorted = rows.join(separator);
        if trailing_newline {
            sorted.push_str(separator);
        }
        ex_replace_range(editor, range.clone(), &sorted, range.start, window, cx);
        Ok(())
    }

    fn ex_substitute(
        &mut self,
        editor: &Entity<InputState>,
        start: usize,
        end: usize,
        args: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let (pattern, replacement, flags) = ex_command::parse_substitute(args)?;
        let state = editor.read(cx);
        let case_insensitive =
            flags.contains('i') || state.vim.as_ref().is_some_and(|vim| vim.ignore_case);
        let regex = regex::RegexBuilder::new(&pattern)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| format!("正则无效: {e}"))?;
        let replacement = vim_replacement_to_regex(&replacement);
        let text = state.text();
        let mut rows = Vec::new();
        let mut replaced_any = false;
        for row in start..=end {
            let line = text.line(row, ropey::LineType::LF).to_string();
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let content = line.trim_end_matches(['\r', '\n']);
            let replaced = if flags.contains('g') {
                regex.replace_all(content, replacement.as_str()).to_string()
            } else {
                regex.replace(content, replacement.as_str()).to_string()
            };
            if replaced != content {
                replaced_any = true;
            }
            rows.push((replaced, ending.to_string()));
        }
        if !replaced_any {
            return Err("E486: 未找到匹配".into());
        }
        let mut output = String::new();
        for (content, ending) in rows {
            output.push_str(&content);
            output.push_str(&ending);
        }
        let range = ex_line_byte_range(text, start, end);
        ex_replace_range(editor, range.clone(), &output, range.start, window, cx);
        Ok(())
    }

    fn ex_global(
        &mut self,
        command: &ex_command::ExCommand,
        editor: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ex_command::ExOutcome, String> {
        let (pattern, inner_text) = ex_command::parse_global(&command.args)?;
        let state = editor.read(cx);
        let text = state.text();
        let last = text.lines_len().saturating_sub(1);
        let (start, end) = if command.range.is_some() {
            self.ex_default_range(command, editor, false, false, cx)?
        } else {
            (0, last)
        };
        let case_insensitive = state.vim.as_ref().is_some_and(|vim| vim.ignore_case);
        let regex = regex::RegexBuilder::new(&pattern)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| format!("正则无效: {e}"))?;
        let invert = command.name == "v" || command.bang;
        let rows: Vec<usize> = (start..=end)
            .filter(|row| {
                let line = text.line(*row, ropey::LineType::LF).to_string();
                let line = line.trim_end_matches(['\r', '\n']);
                regex.is_match(line) != invert
            })
            .collect();
        if rows.is_empty() {
            return Ok(ex_command::ExOutcome::Message("Pattern not found".into()));
        }

        let mut inner = ex_command::parse(&inner_text)?;
        if inner.range.is_some() {
            return Err(":g/:v 的内层命令不能再带范围".into());
        }
        if inner.name == "normal" || inner.name == "norm" {
            if inner.args.trim().is_empty() {
                return Err(":g/:v 的 :normal 缺少按键".into());
            }
            return Ok(ex_command::ExOutcome::Normal {
                keys: inner.args.trim().to_string(),
                rows: Some(rows),
            });
        }
        if inner.name == "y" {
            let mut yanked = String::new();
            for row in &rows {
                let range = ex_line_byte_range(text, *row, *row);
                yanked.push_str(&text.slice(range).to_string());
            }
            cx.update_global::<crate::editor::vim::Registers, _>(|registers, cx| {
                registers.record_yank(&yanked, None, cx);
            });
            let first = *rows.first().unwrap_or(&start);
            ex_goto_row(editor, first, cx);
            return Ok(ex_command::ExOutcome::Close);
        }
        let supported = matches!(inner.name.as_str(), "d" | "s" | "j");
        if !supported {
            return Err(format!(":g/:v 暂不支持内层命令 :{}", inner.name));
        }
        for row in rows.into_iter().rev() {
            inner.range = None;
            self.execute_parsed_command(inner.clone(), Some(row), window, cx)?;
        }
        Ok(ex_command::ExOutcome::Close)
    }

    fn ex_shell(
        &mut self,
        command: &ex_command::ExCommand,
        editor: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ex_command::ExOutcome, String> {
        let shell_command = command.args.trim().to_string();
        if shell_command.is_empty() {
            return Err(":! 缺少 shell 命令".into());
        }
        let range = if command.range.is_some() {
            let (start, end) = self.ex_default_range(command, editor, false, false, cx)?;
            Some(ex_line_byte_range(editor.read(cx).text(), start, end))
        } else {
            None
        };
        let filter_input = range
            .as_ref()
            .map(|r| editor.read(cx).text().slice(r.clone()).to_string());
        let expected_version = editor.read(cx).text_version;

        let (tx, rx) = std::sync::mpsc::channel::<Result<std::process::Output, String>>();
        let cmd_for_thread = shell_command.clone();
        let input_for_thread = filter_input;
        std::thread::spawn(move || {
            let result = (|| -> Result<std::process::Output, String> {
                let mut process = shell_process(&cmd_for_thread);
                process.stdout(std::process::Stdio::piped());
                process.stderr(std::process::Stdio::piped());
                if let Some(input) = input_for_thread {
                    process.stdin(std::process::Stdio::piped());
                    let mut child = process
                        .spawn()
                        .map_err(|e| format!("无法启动 shell: {e}"))?;
                    if let Some(mut stdin) = child.stdin.take() {
                        use std::io::Write as _;
                        stdin
                            .write_all(input.as_bytes())
                            .map_err(|e| format!("写入 shell stdin 失败: {e}"))?;
                    }
                    child
                        .wait_with_output()
                        .map_err(|e| format!("等待 shell 失败: {e}"))
                } else {
                    process
                        .output()
                        .map_err(|e| format!("无法启动 shell: {e}"))
                }
            })();
            let _ = tx.send(result);
        });

        let format_output = |output: &std::process::Output| -> String {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut message = String::new();
            if !stdout.is_empty() {
                message.push_str(&stdout);
            }
            if !stderr.is_empty() {
                if !message.is_empty() && !message.ends_with('\n') {
                    message.push('\n');
                }
                message.push_str(&stderr);
            }
            if message.trim().is_empty() {
                message = format!("shell 退出码 {:?}", output.status.code());
            }
            message
        };

        // 快路径：短命令（<=250ms，如 printf/sed/sort）直接返回结果；
        // 长耗时命令转后台异步完成，避免阻塞 UI 主线程。
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(res) => {
                let output = res?;
                if let Some(range) = range {
                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        return Err(format!("shell 退出码 {:?}: {stderr}", output.status.code()));
                    }
                    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                    ex_replace_range(editor, range.clone(), &stdout, range.start, window, cx);
                    Ok(ex_command::ExOutcome::Close)
                } else {
                    Ok(ex_command::ExOutcome::Message(format_output(&output)))
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let editor_entity = editor.clone();
                let bg_task = cx.background_spawn(async move { rx.recv().ok() });
                cx.spawn(async move |this, cx| {
                    let Some(res) = bg_task.await else { return };
                    this.update(cx, |this, cx| match res {
                        Ok(output) => {
                            if let Some(range) = range {
                                if !output.status.success() {
                                    let stderr = String::from_utf8_lossy(&output.stderr);
                                    this.show_notification(
                                        format!("shell 退出码 {:?}: {stderr}", output.status.code()),
                                        NotificationKind::Warning,
                                        cx,
                                    );
                                } else if editor_entity.read(cx).text_version != expected_version {
                                    this.show_notification(
                                        "后台 shell 过滤完成，但文档已修改，已跳过替换",
                                        NotificationKind::Warning,
                                        cx,
                                    );
                                } else {
                                    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                                    editor_entity.update(cx, |state, cx| {
                                        let current = state.text().to_string();
                                        if range.end <= current.len() {
                                            let mut next = String::with_capacity(current.len() - range.len() + stdout.len());
                                            next.push_str(&current[..range.start]);
                                            next.push_str(&stdout);
                                            next.push_str(&current[range.end..]);
                                            state.set_text(next, cx);
                                        }
                                    });
                                    this.show_notification(
                                        "后台 shell 过滤已应用",
                                        NotificationKind::Info,
                                        cx,
                                    );
                                }
                            } else {
                                this.show_notification(
                                    format_output(&output),
                                    NotificationKind::Info,
                                    cx,
                                );
                            }
                        }
                        Err(err) => {
                            this.show_notification(err, NotificationKind::Warning, cx);
                        }
                    })
                    .ok();
                })
                .detach();
                Ok(ex_command::ExOutcome::Message(format!(
                    "正在后台执行: {shell_command}"
                )))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("shell 后台执行异常中止".into())
            }
        }
    }

    fn ex_set(
        &mut self,
        args: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ex_command::ExOutcome, String> {
        let Some(editor) = self.active_text_editor(cx) else {
            return Err("当前没有可编辑的文本标签".into());
        };
        let options: Vec<&str> = args.split_whitespace().collect();
        if options.is_empty() {
            return Ok(ex_command::ExOutcome::Message(
                self.ex_options_summary(&editor, cx),
            ));
        }
        for option in options {
            match option {
                "nu" | "number" => editor.update(cx, |state, cx| {
                    state.set_line_number(true);
                    cx.notify();
                }),
                "nonu" | "nonumber" => editor.update(cx, |state, cx| {
                    state.set_line_number(false);
                    cx.notify();
                }),
                "rnu" | "relativenumber" => editor.update(cx, |state, cx| {
                    // vim 的 relativenumber 也要求行号栏存在；只开 rnu 时
                    // 仍要显示当前行绝对行号。
                    state.set_line_number(true);
                    if let Some(vim) = state.vim.as_mut() {
                        vim.relative_line_numbers = true;
                    }
                    cx.notify();
                }),
                "nornu" | "norelativenumber" => editor.update(cx, |state, cx| {
                    if let Some(vim) = state.vim.as_mut() {
                        vim.relative_line_numbers = false;
                    }
                    cx.notify();
                }),
                "wrap" => editor.update(cx, |state, cx| {
                    state.set_soft_wrap(true, window, cx);
                }),
                "nowrap" => editor.update(cx, |state, cx| {
                    state.set_soft_wrap(false, window, cx);
                }),
                "ic" | "ignorecase" => {
                    editor.update(cx, |state, cx| {
                        if let Some(vim) = state.vim.as_mut() {
                            vim.ignore_case = true;
                        }
                        if let Some(panel) = state.search_panel.clone() {
                            panel.update(cx, |panel, cx| {
                                panel.set_case_insensitive(true, cx);
                            });
                        }
                        cx.notify();
                    });
                }
                "noic" | "noignorecase" => {
                    editor.update(cx, |state, cx| {
                        if let Some(vim) = state.vim.as_mut() {
                            vim.ignore_case = false;
                        }
                        if let Some(panel) = state.search_panel.clone() {
                            panel.update(cx, |panel, cx| {
                                panel.set_case_insensitive(false, cx);
                            });
                        }
                        cx.notify();
                    });
                }
                other => return Err(format!("未知选项：{other}")),
            }
        }
        Ok(ex_command::ExOutcome::Close)
    }

    fn ex_options_summary(&self, editor: &Entity<InputState>, cx: &App) -> String {
        let state = editor.read(cx);
        let line_number = state.mode.line_number();
        let vim = state.vim.as_ref();
        format!(
            "{} {} {} {}",
            if line_number { "nu" } else { "nonu" },
            if vim.is_some_and(|vim| vim.relative_line_numbers) {
                "rnu"
            } else {
                "nornu"
            },
            if state.soft_wrap { "wrap" } else { "nowrap" },
            if vim.is_some_and(|vim| vim.ignore_case) {
                "ic"
            } else {
                "noic"
            }
        )
    }

    fn ex_clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.active_text_editor(cx) {
            editor.update(cx, |state, cx| {
                if let Some(panel) = state.search_panel.clone() {
                    panel.update(cx, |panel, cx| panel.hide(window, cx));
                }
            });
        }
    }

    fn ex_marks_message(&self, editor: &Entity<InputState>, cx: &App) -> String {
        let state = editor.read(cx);
        let text = state.text();
        let marks = crate::editor::vim::Marks::global(cx).entries();
        if marks.is_empty() {
            return "No marks".into();
        }
        marks
            .into_iter()
            .map(|(name, offset)| {
                let point = text.offset_to_point(offset.min(text.len()));
                format!("{}  {}:{}", name, point.row + 1, point.column + 1)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn shell_process(command: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        let mut process = std::process::Command::new("cmd");
        process.arg("/C").arg(command);
        process
    }
    #[cfg(not(windows))]
    {
        let mut process = std::process::Command::new("sh");
        process.arg("-c").arg(command);
        process
    }
}

/// Ex 命令的行范围：把 0-based 行号（含末行）换算成字节区间。
fn ex_line_byte_range(text: &ropey::Rope, start: usize, end: usize) -> std::ops::Range<usize> {
    let last = text.lines_len().saturating_sub(1);
    let start = start.min(last);
    let end = end.min(last);
    let start_byte = text.line_start_offset(start);
    let end_byte = if end < last {
        text.line_start_offset(end + 1)
    } else {
        text.len()
    };
    start_byte..end_byte
}

fn ex_goto_row(editor: &Entity<InputState>, row: usize, cx: &mut App) {
    editor.update(cx, |state, cx| {
        let row = row.min(state.text().lines_len().saturating_sub(1));
        let offset = state.text().line_start_offset(row);
        state.selected_range = (offset..offset).into();
        state.scroll_to_center(offset, cx);
        cx.notify();
    });
}

fn ex_replace_range(
    editor: &Entity<InputState>,
    range: std::ops::Range<usize>,
    text: &str,
    cursor: usize,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |state, cx| {
        let utf16 = state.range_to_utf16(&range);
        state.replace_text_in_range_silent(Some(utf16), text, window, cx);
        let pos = cursor.min(state.text().len());
        state.selected_range = (pos..pos).into();
        state.scroll_to_center(pos, cx);
        cx.notify();
    });
}

fn ex_registers_message(cx: &App) -> String {
    let entries = crate::editor::vim::Registers::global(cx).entries();
    if entries.is_empty() {
        return "No registers".into();
    }
    entries
        .into_iter()
        .map(|(name, value)| {
            let mut preview = value.replace('\n', "\\n");
            if preview.len() > 120 {
                preview.truncate(120);
                preview.push('…');
            }
            format!("{name}  {preview}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// vim 替换串的 `\1` / `&` 转成 regex crate 的 `$1` / `$0`。
fn vim_replacement_to_regex(replacement: &str) -> String {
    let chars: Vec<char> = replacement.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            out.push('$');
            out.push(chars[i + 1]);
            i += 2;
        } else if chars[i] == '&' {
            out.push_str("$0");
            i += 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}
