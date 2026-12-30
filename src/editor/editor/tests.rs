use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// `line_ending = None` 表示「跟平台默认」，即 [`LineEnding::detect`] 对
    /// **无换行文本**的取值（windows 为 CRLF，其余为 LF）。断言必须跟着平台走，
    /// 否则同一份用例在 unix 与 windows 上结论相反。
    fn platform_default_eol() -> LineEnding {
        if cfg!(windows) {
            LineEnding::Windows
        } else {
            LineEnding::Unix
        }
    }

    /// 把只含 LF 的文本按平台默认行尾展开。
    fn with_platform_default_eol(text: &str) -> String {
        if cfg!(windows) {
            text.replace('\n', "\r\n")
        } else {
            text.to_string()
        }
    }

    /// 回归：标签页组切换后 `#live` 的 md 文件必须保持实时渲染。
    /// `restore_file_from_cache` 曾构造了 `LiveMarkdownView` 却以 `live: None`
    /// 存入 `EditorFile`，导致切组回来后退化为纯文本编辑态。
    #[gpui::test]
    fn restore_live_tab_from_cache_keeps_live_view(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        let info = EditorOpenFileInfo {
            id: "notes.md#live".into(),
            path: "notes.md".into(),
            label: "notes.md".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("# hi\n".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        cx.update(|window, cx| {
            let cached = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("# hi\n", window, cx);
                state
            });
            editor.update(cx, |editor, cx| {
                editor.restore_file_from_cache(&info, cached, window, cx);
            });
            let live_ok = editor.read(cx).open_files.iter().any(|f| {
                f.id.as_ref() == "notes.md#live"
                    && f.live().is_some()
                    && f.live()
                        .is_some_and(|live| live.read(cx).text() == "# hi\n")
            });
            assert!(
                live_ok,
                "live tab must keep its LiveMarkdownView after restore"
            );
        });
    }

    /// 问题标签页聚合所有打开的代码标签的语法/LSP 诊断：
    /// 分组、按严重级别排序、点击跳回目标文件并选中诊断范围；
    /// 诊断更新后快照跟着刷新，且问题标签本身不参与文件树持久化。
    #[gpui::test]
    fn problems_tab_aggregates_diagnostics_updates_and_jumps(cx: &mut gpui::TestAppContext) {
        use crate::editor::problems::PROBLEMS_TAB_ID;
        use crate::editor::syntax::{Diagnostic, DiagnosticSeverity};

        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
            crate::components::init(cx);
            crate::editor::lsp::LspManager::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div().size_full().child(self.editor.clone())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        let dir = std::env::temp_dir().join(format!("deepterm-problems-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path_a = dir.join("a.rs");
        let path_b = dir.join("b.rs");
        std::fs::write(&path_a, "let a = 1;\nlet b = 2;\n").unwrap();
        std::fs::write(&path_b, "let c = 3;\n").unwrap();
        let id_a = Editor::local_tab_id(&path_a);
        let id_b = Editor::local_tab_id(&path_b);

        with_lsp_disabled(|| {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    for (path, content) in [
                        (&path_a, "let a = 1;\nlet b = 2;\n"),
                        (&path_b, "let c = 3;\n"),
                    ] {
                        editor.open_file_with_content(
                            OpenFileRequest {
                                tab_id: Editor::local_tab_id(path),
                                path_str: path.to_string_lossy().to_string(),
                                content: content.to_string(),
                                path: path.clone(),
                                ssh_config: None,
                                encoding: FileEncoding::Utf8,
                                read_only: false,
                                is_loading: false,
                                live_mode: false,
                            },
                            window,
                            cx,
                        );
                    }
                });
            });
        });
        cx.run_until_parked();

        let input_a = editor.read_with(cx, |e, _| {
            e.open_files
                .iter()
                .find(|f| f.id.as_ref() == id_a)
                .expect("a.rs open")
                .editor_state
                .clone()
        });
        let input_b = editor.read_with(cx, |e, _| {
            e.open_files
                .iter()
                .find(|f| f.id.as_ref() == id_b)
                .expect("b.rs open")
                .editor_state
                .clone()
        });
        input_a.update(cx, |state, cx| {
            state.set_diagnostics(vec![
                Diagnostic::new(6..7, DiagnosticSeverity::Warning, "unused").with_source("rustc"),
                Diagnostic::new(0..3, DiagnosticSeverity::Error, "bad")
                    .with_source("rust-analyzer"),
            ]);
            cx.notify();
        });
        input_b.update(cx, |state, cx| {
            state.set_diagnostics(vec![
                Diagnostic::new(0..3, DiagnosticSeverity::Info, "note").with_source("clippy"),
            ]);
            cx.notify();
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.open_problems_tab(window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let view = editor.read_with(cx, |editor, app| {
            assert_eq!(editor.active_file_id.as_deref(), Some(PROBLEMS_TAB_ID));
            assert_eq!(editor.open_files.last().unwrap().label.as_str(), "问题");
            assert!(
                editor
                    .open_files
                    .iter()
                    .any(|f| f.id.as_ref() == PROBLEMS_TAB_ID && f.problems().is_some())
            );
            assert!(
                editor.active_text_editor(app).is_none(),
                "problems tab is not a text editor"
            );
            assert!(editor.active_location().is_none());
            assert_eq!(
                editor.get_open_files_info(app).len(),
                2,
                "problems tab must stay out of file-tree state"
            );
            editor
                .open_files
                .iter()
                .find_map(|f| f.problems().cloned())
                .expect("problems view")
        });

        let snapshot = view.read_with(cx, |view, _| view.snapshot().clone());
        assert_eq!(snapshot.total(), 3);
        assert_eq!(
            (
                snapshot.errors,
                snapshot.warnings,
                snapshot.infos,
                snapshot.hints
            ),
            (1, 1, 1, 0)
        );
        assert_eq!(snapshot.groups.len(), 2);
        let a_group = snapshot
            .groups
            .iter()
            .find(|g| g.tab_id.as_ref() == id_a)
            .expect("a.rs group");
        assert_eq!(a_group.entries.len(), 2);
        // 同一文件内错误排在警告前；行列按 1 基显示。
        assert_eq!(a_group.entries[0].severity, DiagnosticSeverity::Error);
        assert_eq!(a_group.entries[0].range, 0..3);
        assert_eq!(a_group.entries[0].position_label(), "1:1");
        assert_eq!(a_group.entries[1].severity, DiagnosticSeverity::Warning);
        assert_eq!(a_group.entries[1].position_label(), "1:7");

        // 点击问题：切回目标文件、选中范围、问题标签保留在标签栏。
        let jump_range = a_group.entries[0].range.clone();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_problem_entry(&id_a, &jump_range, window, cx);
            });
        });
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.active_file_id.as_deref(), Some(id_a.as_str()));
            assert!(
                editor
                    .open_files
                    .iter()
                    .any(|f| f.id.as_ref() == PROBLEMS_TAB_ID)
            );
        });
        assert_eq!(
            input_a.read_with(cx, |state, _| state.selected_range),
            (0..3).into()
        );

        // 后台诊断更新：即使问题标签不在前台，快照也应刷新。
        input_a.update(cx, |state, cx| {
            state.set_diagnostics(vec![
                Diagnostic::new(0..3, DiagnosticSeverity::Error, "still bad")
                    .with_source("rust-analyzer"),
            ]);
            cx.notify();
        });
        cx.run_until_parked();
        let updated = view.read_with(cx, |view, _| view.snapshot().clone());
        assert_eq!(updated.total(), 2);
        assert_eq!((updated.errors, updated.warnings, updated.infos), (1, 0, 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Code Action 请求要把当前行重叠的诊断转回 LSP 形态一并送出；
    /// 其它行的诊断不能混进来。
    #[test]
    fn code_action_context_diagnostics_filters_to_line_and_converts() {
        use crate::editor::syntax::{Diagnostic, DiagnosticSet, DiagnosticSeverity};

        let text = ropey::Rope::from("let a = 1;\nlet b = 2;\nlet c = 3;\n");
        let mut set = DiagnosticSet::new(&text);
        set.set(
            vec![
                Diagnostic::new(0..3, DiagnosticSeverity::Warning, "first").with_source("rustc"),
                Diagnostic::new(11..14, DiagnosticSeverity::Error, "second")
                    .with_source("rust-analyzer"),
                Diagnostic::new(26..29, DiagnosticSeverity::Hint, "third"),
            ],
            &text,
        );
        let line = 1;
        let range = text.line_start_offset(line)..text.line_content_end_offset(line);
        let got = super::code_action_context_diagnostics(&text, &set, range);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].message, "second");
        assert_eq!(got[0].severity, Some(lsp_types::DiagnosticSeverity::ERROR));
        assert_eq!(got[0].source.as_deref(), Some("rust-analyzer"));
        assert_eq!(got[0].range.start, lsp_types::Position::new(1, 0));
        assert_eq!(got[0].range.end, lsp_types::Position::new(1, 3));
    }

    /// LSP 报文日志是编辑器标签，而不是盖在底部的小弹窗：
    /// 同一服务器重复打开复用同一标签，多个服务器各有自己的标签；
    /// 它不参与文本编辑/保存/文件树状态持久化。
    #[gpui::test]
    fn lsp_log_view_opens_as_editor_tab(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
            crate::editor::lsp::LspManager::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div().size_full().child(self.editor.clone())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        let mk_key = |root: &str, language: &str| crate::editor::lsp::project::ServerKey {
            root: std::path::PathBuf::from(root),
            language: language.to_string(),
            ssh_config: None,
        };
        let key_a = mk_key("/tmp/proj-a", "rust");
        let key_b = mk_key("/tmp/proj-b", "rust");

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_lsp_log_view(&key_a, window, cx);
                // 同一服务器再次 View Logs：复用已打开的日志标签。
                editor.open_lsp_log_view(&key_a, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.open_files.len(), 1);
            assert_eq!(editor.tab_bar.read(cx).tabs.len(), 1);
            let file = &editor.open_files[0];
            assert_eq!(file.id, "lsp-log:local:rust:/tmp/proj-a");
            assert!(file.log().is_some(), "log tab must use TabContent::LspLog");
            assert!(editor.active_file_id.as_ref() == Some(&file.id));
            assert!(
                editor.active_text_editor(cx).is_none(),
                "log tab is not a text editor"
            );
            assert!(editor.active_location().is_none());
            assert!(
                editor.get_open_files_info(cx).is_empty(),
                "log tabs are ephemeral and must not enter file-tree state"
            );
        });
        editor.update(cx, |editor, cx| {
            assert!(!editor.file_is_dirty(&editor.open_files[0], cx));
        });

        // 另一个服务器：新开一个日志标签并激活。
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_lsp_log_view(&key_b, window, cx);
            });
        });
        cx.run_until_parked();
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.open_files.len(), 2);
            assert_eq!(editor.tab_bar.read(cx).tabs.len(), 2);
            assert_eq!(
                editor.active_file_id.as_deref(),
                Some("lsp-log:local:rust:/tmp/proj-b")
            );
        });

        // 切回 A：命中的是已有标签，不新增。
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_lsp_log_view(&key_a, window, cx);
            });
        });
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.open_files.len(), 2);
            assert_eq!(editor.tab_bar.read(cx).tabs.len(), 2);
            assert_eq!(
                editor.active_file_id.as_deref(),
                Some("lsp-log:local:rust:/tmp/proj-a")
            );
        });

        // 关闭 A 后回落到 B；再关掉 B，编辑器清空。
        editor.update(cx, |editor, cx| {
            editor.close_file_direct("lsp-log:local:rust:/tmp/proj-a", cx);
        });
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.open_files.len(), 1);
            assert_eq!(editor.tab_bar.read(cx).tabs.len(), 1);
            assert_eq!(
                editor.active_file_id.as_deref(),
                Some("lsp-log:local:rust:/tmp/proj-b")
            );
        });
        editor.update(cx, |editor, cx| {
            editor.close_file_direct("lsp-log:local:rust:/tmp/proj-b", cx);
        });
        editor.read_with(cx, |editor, cx| {
            assert!(editor.open_files.is_empty());
            assert!(editor.tab_bar.read(cx).tabs.is_empty());
            assert!(editor.active_file_id.is_none());
        });
    }

    /// 回归：Windows 上 CRLF 的 md 用 live 模式打开、一字未改，关闭确认
    /// 不得判为「有未保存的更改」。
    ///
    /// live 模型（`split_lines`）会剥掉 `\r`，关闭前把防抖文本落进影子
    /// `InputState` 时写入的就是 LF 归一化文本；此前它与保留 CRLF 行尾的
    /// `original_content` 直接字符串比较，未修改也被判脏，弹「有未保存的更改」。
    #[gpui::test]
    fn live_tab_with_crlf_content_is_clean_without_edits(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        // 关掉 LSP 接入：打开文件会尝试连语言服务器（`smol::spawn` 到全局
        // 执行器），会被 gpui 的 TestScheduler 判为非确定性并 abort 整个测试二进制。
        with_lsp_disabled(|| {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.open_file_with_content(
                        OpenFileRequest {
                            tab_id: "notes.md#live".into(),
                            path_str: "notes.md".into(),
                            content: "line1\r\nline2\r\n".to_string(),
                            path: std::path::PathBuf::from("notes.md"),
                            ssh_config: None,
                            encoding: FileEncoding::Utf8,
                            read_only: false,
                            is_loading: false,
                            live_mode: true,
                        },
                        window,
                        cx,
                    );
                    // `close_file` 的第一步：把防抖中的 live 文本同步进影子
                    // InputState。正是这次同步把影子文本变成 LF。
                    editor.flush_all_live_shadows(cx);
                    let file = editor
                        .open_files
                        .iter()
                        .find(|f| f.id.as_ref() == "notes.md#live")
                        .expect("live tab should be open");
                    assert!(
                        !editor.file_is_dirty(file, cx),
                        "CRLF md opened in live mode must not read as modified"
                    );
                });
            });
        });
    }

    /// 回归：切文件树后恢复 live 草稿，脏状态必须跟着草稿走。
    /// 磁盘基线是 CRLF、影子草稿是 LF（live 模型归一化后的形态）：
    /// 只差行尾的草稿不能判脏；有真实编辑的必须判脏（不能被归一化抹平）。
    #[gpui::test]
    fn restored_live_tab_crlf_baseline_dirty_state(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        let mk_info = |id: &str, path: &str| EditorOpenFileInfo {
            id: id.into(),
            path: path.into(),
            label: path.into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("a\r\nb\r\n".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        let clean = mk_info("clean.md#live", "clean.md");
        let edited = mk_info("edited.md#live", "edited.md");
        cx.update(|window, cx| {
            let cached_clean = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("a\nb\n", window, cx);
                state
            });
            let cached_edited = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("a\nX\nb\n", window, cx);
                state
            });
            editor.update(cx, |editor, cx| {
                editor.restore_file_from_cache(&clean, cached_clean, window, cx);
                editor.restore_file_from_cache(&edited, cached_edited, window, cx);

                let clean_file = editor
                    .open_files
                    .iter()
                    .find(|f| f.id.as_ref() == "clean.md#live")
                    .expect("clean tab should be restored");
                assert!(!clean_file.dirty, "行尾差异不构成未保存修改（tab 标记）");
                assert!(
                    !editor.file_is_dirty(clean_file, cx),
                    "行尾差异不构成未保存修改（关闭确认）"
                );

                let edited_file = editor
                    .open_files
                    .iter()
                    .find(|f| f.id.as_ref() == "edited.md#live")
                    .expect("edited tab should be restored");
                assert!(edited_file.dirty, "真实编辑的草稿必须标脏（tab 标记）");
                assert!(
                    editor.file_is_dirty(edited_file, cx),
                    "真实编辑的草稿必须标脏（关闭确认）"
                );
            });
        });
    }

    /// 回归：普通编辑器的脏检查先比长度，插入/删除类击键不再构造全文
    /// `SharedString`；长度相同（替换、改回原样）仍走精确比较。
    #[gpui::test]
    fn plain_editor_dirty_check_covers_length_changes(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        with_lsp_disabled(|| {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.open_file_with_content(
                        OpenFileRequest {
                            tab_id: "plain.txt".into(),
                            path_str: "plain.txt".into(),
                            content: "abc".to_string(),
                            path: std::path::PathBuf::from("plain.txt"),
                            ssh_config: None,
                            encoding: FileEncoding::Utf8,
                            read_only: false,
                            is_loading: false,
                            live_mode: false,
                        },
                        window,
                        cx,
                    );
                    let state = editor
                        .open_files
                        .iter()
                        .find(|f| f.id.as_ref() == "plain.txt")
                        .expect("tab should be open")
                        .editor_state
                        .clone();
                    let is_dirty = |editor: &Editor, cx: &mut gpui::App| {
                        let file = editor
                            .open_files
                            .iter()
                            .find(|f| f.id.as_ref() == "plain.txt")
                            .expect("tab should stay open");
                        editor.file_is_dirty(file, cx)
                    };
                    assert!(!is_dirty(editor, cx), "初始内容与基线一致");
                    state.update(cx, |state, cx| state.set_value("abcd", window, cx));
                    assert!(is_dirty(editor, cx), "插入后长度不同");
                    state.update(cx, |state, cx| state.set_value("abXd", window, cx));
                    assert!(is_dirty(editor, cx), "同长度替换仍要精确判脏");
                    state.update(cx, |state, cx| state.set_value("abc", window, cx));
                    assert!(!is_dirty(editor, cx), "改回基线内容应恢复干净");
                });
            });
        });
    }

    /// 回归：恢复标签页组时，**已消失的文件**必须静默关掉标签，不弹模态框。
    ///
    /// 恢复会重新加载每个打开的文件，而文件可能在组被挂起期间被删掉/移走，
    /// 远端也可能连不上。曾经这类失败会走和「用户主动打开」同一条路径，弹出
    /// 「无法读取文件：No such file or directory (os error 2)」的模态框——
    /// 用户没做错什么，也不知道该点哪个按钮（「重新加载」只会再失败一次）。
    ///
    /// 这条断言的是恢复路径**不弹窗**：没有 window 也不该 panic，且失败后
    /// 该标签被清掉、不会留下一个永远加载中的空壳。
    #[gpui::test]
    fn restore_of_vanished_file_closes_tab_without_prompt(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());

        // 指向一个保证不存在的路径，模拟「文件在挂起期间被删掉」。
        let missing = std::env::temp_dir().join("deepterm-restore-vanished-does-not-exist.txt");
        let _ = std::fs::remove_file(&missing);
        assert!(!missing.exists(), "前提：该路径必须不存在");

        let info = EditorOpenFileInfo {
            id: format!("editor-{}", missing.display()).into(),
            path: missing.to_string_lossy().to_string(),
            label: "vanished.txt".into(),
            ssh_config: None,
            is_loading: false,
            original_content: None,
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.restore_from_info(
                    vec![info],
                    None,
                    RestoreBuffers {
                        states: &HashMap::new(),
                        diffs: &HashMap::new(),
                        lsp_sessions: &mut HashMap::new(),
                    },
                    window,
                    cx,
                );
            });
        });
        // 让后台加载跑完并回到 UI 线程处理失败。
        cx.run_until_parked();

        editor.read_with(cx, |editor, _| {
            assert!(
                editor.open_files.iter().all(|f| !f.is_loading),
                "失败后不该留下永远加载中的标签"
            );
        });
    }

    /// 回归：标签页组切换后 git diff tab 必须重建 DiffView，而不是空白纯文本页。
    /// `restore_file_from_cache` 曾以 `diff: None` 存入，导致切组回来后空白。
    #[gpui::test]
    fn restore_diff_tab_from_cache_rebuilds_diff_view(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        // 用临时 git 仓库构造可恢复的 diff 上下文：DiffView 后台加载即可，
        // 断言只关心 tab 重建后 `diff.is_some()`（非空白纯文本）。
        let tmp =
            std::env::temp_dir().join(format!("deepterm-diff-restore-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let _ = crate::editor::git_repository::git_command()
            .args(["init", "--quiet"])
            .current_dir(&tmp)
            .output();
        let repo = crate::editor::git_repository::GitRepository::find(&tmp, true, None)
            .expect("find repo")
            .expect("should find temp repo");
        // tab id 现含仓库标识（diff_tab_id），用同一规则构造期望 id
        //（repo.root() 是 rev-parse 的输出，macOS 上 /tmp 可能解析为
        // /private/tmp，不能拿 tmp 原样拼）。
        let diff_id: String = Editor::diff_tab_id("test.txt", &repo);
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_diff_file_loading("test.txt".to_string(), repo, false, window, cx);
            });
        });
        let state = editor.update(cx, |editor, cx| editor.save_to_file_tree_state(cx));
        assert_eq!(state.open_files_info.len(), 1);
        assert!(
            state.open_files_info[0].diff_repo.is_some(),
            "diff tab must carry its repo for reload"
        );
        let diff_key: SharedString = diff_id.clone().into();
        assert!(
            !state.cached_editor_states.contains_key(&diff_key),
            "diff placeholder state must not be cached as text"
        );
        // 路径一：整实体复用（保留未保存编辑），走真实切组路径。
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.restore_from_file_tree_state(state, window, cx);
            });
            let diff_ok = editor
                .read(cx)
                .open_files
                .iter()
                .any(|f| f.id.as_ref() == diff_id && f.diff().is_some());
            assert!(diff_ok, "diff tab must reuse its DiffView after restore");
        });
        // 路径二：无实体缓存时后台重载（兜底），同样不能是空白纯文本页。
        let state2 = editor.update(cx, |editor, cx| editor.save_to_file_tree_state(cx));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                let infos = state2.open_files_info.clone();
                let active = state2.active_file_id.clone();
                let empty_text: std::collections::HashMap<SharedString, Entity<InputState>> =
                    std::collections::HashMap::new();
                let empty_diff: std::collections::HashMap<
                    SharedString,
                    Entity<crate::editor::diff::DiffView>,
                > = std::collections::HashMap::new();
                let mut empty_lsp = LspSessionMap::new();
                editor.restore_from_info(
                    infos,
                    active,
                    RestoreBuffers {
                        states: &empty_text,
                        diffs: &empty_diff,
                        lsp_sessions: &mut empty_lsp,
                    },
                    window,
                    cx,
                );
            });
            let diff_ok = editor
                .read(cx)
                .open_files
                .iter()
                .any(|f| f.id.as_ref() == diff_id && f.diff().is_some());
            assert!(diff_ok, "diff tab must rebuild its DiffView after restore");
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 在已建好的编辑器上恢复一个 `restore-<tag>.rs` 标签，供 LSP 换手用例复用。
    ///
    /// 路径带 `tag`：两个用例并行跑时不能共用同一路径，否则文件监视器的
    /// 注册/注销会互相干扰。
    fn lsp_restore_tab(
        editor: &gpui::Entity<Editor>,
        cx: &mut gpui::VisualTestContext,
        tag: &str,
    ) -> EditorOpenFileInfo {
        let path = std::env::temp_dir().join(format!("deepterm-lsp-restore-{tag}.rs"));
        let info = EditorOpenFileInfo {
            id: format!("editor-{}", path.display()).into(),
            path: path.to_string_lossy().to_string(),
            label: "restore.rs".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("fn main() {}\n".into()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        cx.update(|window, cx| {
            let cached = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("fn main() {}\n", window, cx);
                state
            });
            with_lsp_disabled(|| {
                editor.update(cx, |editor, cx| {
                    editor.restore_file_from_cache(&info, cached, window, cx)
                });
            });
        });
        info
    }

    /// 给 `tab_id` 对应的标签安装会话；`active` 决定它「仍连着」还是「已断开」。
    fn install_lsp_session(
        editor: &gpui::Entity<Editor>,
        tab_id: &SharedString,
        active: bool,
        cx: &mut gpui::VisualTestContext,
    ) {
        editor.update(cx, |editor, _| {
            let file = editor
                .open_files
                .iter_mut()
                .find(|f| &f.id == tab_id)
                .expect("fixture tab must exist");
            let state = file.editor_state.downgrade();
            let mut session = crate::editor::lsp::session::LspSession::new(
                Path::new(&file.path),
                "rust",
                state,
                None,
            )
            .expect("session");
            if active {
                session.mark_active_for_test();
            }
            file.lsp = Some(session);
        });
    }

    /// 回归：切标签页组/文件树后，LSP 会话必须随编辑器状态一起换手。
    ///
    /// 背景：`FileTreeEditorState` 原本只保存文本与 tab，`restore_file_from_cache`
    /// 又硬编码 `lsp: None`。切走时 `LspSession::drop` 发了 `didClose`，切回来
    /// 服务器进程还在、编辑器却没有 client——hover/跳转/补全全部静默失效。
    #[gpui::test]
    fn lsp_session_survives_file_tree_state_restore(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| Host {
            editor: cx.new(|cx| Editor::new(window, cx)),
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let info = lsp_restore_tab(&editor, cx, "survives");
        install_lsp_session(&editor, &info.id, true, cx);

        let state = editor.update(cx, |editor, cx| editor.save_to_file_tree_state(cx));
        assert!(
            state.cached_lsp_sessions.contains_key(&info.id),
            "live LSP session must be parked in FileTreeEditorState"
        );
        assert!(
            editor.read_with(cx, |editor, _| editor.open_files.is_empty()),
            "save must clear the editor"
        );

        cx.update(|window, cx| {
            with_lsp_disabled(|| {
                editor.update(cx, |editor, cx| {
                    editor.restore_from_file_tree_state(state, window, cx)
                });
            });
        });
        editor.read_with(cx, |editor, _| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.id == info.id)
                .expect("tab must be restored");
            assert!(
                file.lsp.as_ref().is_some_and(|session| session.is_active()),
                "restored tab must keep its connected LSP session (hover/jump depend on it)"
            );
        });
    }

    /// 回归：断开/未就绪的会话不得在恢复时被原样复活，旧 Ready 状态也要清掉。
    ///
    /// 覆盖服务器在切走期间崩溃、用户 Stop、握手没完成就切走这三种情况：
    /// 会话没有可用 client，原样放回只会让 `active_lsp_session()` 拿到空壳，
    /// hover/跳转继续静默失败。
    #[gpui::test]
    fn restore_drops_disconnected_lsp_session_and_clears_stale_status(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| Host {
            editor: cx.new(|cx| Editor::new(window, cx)),
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let info = lsp_restore_tab(&editor, cx, "drops");
        install_lsp_session(&editor, &info.id, false, cx);
        editor.update(cx, |editor, cx| {
            editor.open_files[0].editor_state.update(cx, |state, _| {
                state.set_lsp_status(Some(crate::editor::lsp::status::LspStatus::Ready {
                    errors: 2,
                    warnings: 1,
                }));
            });
        });

        let state = editor.update(cx, |editor, cx| editor.save_to_file_tree_state(cx));
        assert!(
            state.cached_lsp_sessions.contains_key(&info.id),
            "even a disconnected session is parked with the state"
        );

        cx.update(|window, cx| {
            with_lsp_disabled(|| {
                editor.update(cx, |editor, cx| {
                    editor.restore_from_file_tree_state(state, window, cx)
                });
            });
        });
        editor.read_with(cx, |editor, cx| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.id == info.id)
                .expect("tab must be restored");
            assert!(
                file.lsp.is_none(),
                "disconnected session must not be resurrected"
            );
            assert!(
                file.editor_state.read(cx).lsp_status().is_none(),
                "stale Ready status must be cleared before reconnecting"
            );
        });
    }

    /// 回归（B4）：两个不同仓库的同名相对路径不得共用 diff tab。
    /// 此前 tab id 只有 `diff-{relpath}`，第二个仓库的 src/main.rs 会命中
    /// 第一个仓库的旧 tab，显示错误内容。
    #[gpui::test]
    fn diff_tabs_from_distinct_repos_do_not_collide(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct EditorHost(gpui::Entity<Editor>);
        impl gpui::Render for EditorHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| EditorHost(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());

        let mk_repo = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "deepterm-diff-collide-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let _ = crate::editor::git_repository::git_command()
                .args(["init", "--quiet"])
                .current_dir(&dir)
                .output();
            dir
        };
        let dir_a = mk_repo("a");
        let dir_b = mk_repo("b");
        let repo_a = crate::editor::git_repository::GitRepository::find(&dir_a, true, None)
            .unwrap()
            .expect("repo a");
        let repo_b = crate::editor::git_repository::GitRepository::find(&dir_b, true, None)
            .unwrap()
            .expect("repo b");

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_diff_file_loading(
                    "src/main.rs".to_string(),
                    repo_a.clone(),
                    false,
                    window,
                    cx,
                );
                editor.open_diff_file_loading(
                    "src/main.rs".to_string(),
                    repo_b.clone(),
                    false,
                    window,
                    cx,
                );
            });
        });
        editor.read_with(cx, |editor, _cx| {
            let ids: Vec<&SharedString> = editor
                .open_files
                .iter()
                .filter(|f| f.diff().is_some())
                .map(|f| &f.id)
                .collect();
            assert_eq!(
                ids.len(),
                2,
                "两个仓库的同名路径必须是两个独立 tab: {ids:?}"
            );
            assert_ne!(ids[0], ids[1]);
            // 每个仓库各有一个可解析到自身的 repo。
            let repos: Vec<&crate::editor::git_repository::GitRepository> = editor
                .open_files
                .iter()
                .filter_map(|f| f.diff_repo())
                .collect();
            assert_eq!(repos.len(), 2);
            assert_ne!(repos[0].root(), repos[1].root());
        });

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// 回归：窗口拉宽时编辑器必须按比例跟着变宽（而不是钉死在拖拽宽度上），
    /// 且拖拽/最小宽度语义保持精确（固定 px，不经过 flex）。
    #[gpui::test]
    fn editor_width_follows_window(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct WidthHost {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for WidthHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(self.editor.clone())
                    .child(gpui::div().flex_1())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            WidthHost { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let info = EditorOpenFileInfo {
            id: "a.txt".into(),
            path: "a.txt".into(),
            label: "a.txt".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("hello\n".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        cx.update(|window, cx| {
            let cached = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("hello\n", window, cx);
                state
            });
            editor.update(cx, |editor, cx| {
                editor.restore_file_from_cache(&info, cached, window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let w0: f32 = cx.update(|window, _| window.viewport_size().width.into());
        let w1 = cx
            .debug_bounds("editor-panel-width")
            .map(|b| f32::from(b.size.width))
            .unwrap_or(-1.0);
        assert!((w1 - 680.0).abs() <= 1.0, "default width, got {w1:.1}");
        // 窗口跟随吃“变化量”（测试 harness 的 viewport 固定 1920，
        // resize 测不出，直接调 `apply_window_follow` 验证数学）。
        // 窗口 1200 -> 1600（+400）：编辑器吃掉一半增量。
        editor.update(cx, |e, _| {
            e.last_window_width = w0;
            e.apply_window_follow(w0 + 400.0);
            assert!(
                (e.width - 880.0).abs() <= 0.5,
                "editor must take half the window growth, width={:.1}",
                e.width
            );
            // 同一宽度重复调不漂移。
            e.apply_window_follow(w0 + 400.0);
            assert!(
                (e.width - 880.0).abs() <= 0.5,
                "no drift, width={:.1}",
                e.width
            );
            // 窗口骤窄：按比例收缩，钳在最小宽度。
            e.apply_window_follow(200.0);
            assert!(
                (e.width - EDITOR_MIN_WIDTH).abs() <= 0.5,
                "shrinks with floor, width={:.1}",
                e.width
            );
            // 上限：已到 limit 时窗口继续变宽也不增长，避免把主区挤出窗口。
            e.width = 480.0;
            e.window_follow_limit = 500.0;
            e.apply_window_follow(600.0); // last=200 → dw=400
            assert!(
                (e.width - 500.0).abs() <= 0.5,
                "follow must respect limit, width={:.1}",
                e.width
            );
            e.window_follow_limit = f32::INFINITY;
        });
        let w2 = 880.0;
        // 拖拽 1:1 且最小宽度钳制精确（247px 上限内直接算，不依赖鼠标事件）。
        editor.update(cx, |e, _| {
            e.width = w2;
            e.start_resize(gpui::px(1000.0));
            e.update_resize(gpui::px(900.0));
            assert!(
                (e.width - (w2 - 100.0)).abs() <= 0.5,
                "drag must track 1:1, width={:.1} base={w2:.1}",
                e.width
            );
            e.update_resize(gpui::px(-10000.0));
            assert!(
                (e.width - EDITOR_MIN_WIDTH).abs() <= 0.5,
                "min width clamp must be exact, width={:.1}",
                e.width
            );
            // 上限：拖拽同样不能超过 limit（固定 px 是硬约束，不交给 flex 收缩）。
            e.window_follow_limit = 500.0;
            e.update_resize(gpui::px(20000.0));
            assert!(
                (e.width - 500.0).abs() <= 0.5,
                "drag must respect limit, width={:.1}",
                e.width
            );
            e.window_follow_limit = f32::INFINITY;
            e.end_resize();
        });
    }

    /// 侧边栏改变宽度（显隐/拖拽）时，编辑器必须按同一比例分摊，
    /// 而不是让主区（终端）独吞全部增量。
    #[gpui::test]
    fn editor_shares_sidebar_width_change(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct WidthHost {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for WidthHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(self.editor.clone())
                    .child(gpui::div().flex_1())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            WidthHost { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let info = EditorOpenFileInfo {
            id: "a.txt".into(),
            path: "a.txt".into(),
            label: "a.txt".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("hello\n".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        // 空编辑器不参与分摊：侧边栏宽度变化全部归主区。
        editor.update(cx, |e, cx| {
            e.open_files.clear();
            e.active_file_id = None;
            e.width = EDITOR_DEFAULT_WIDTH;
            e.follow_sidebar_width(280.0, 10_000.0, 0, cx);
            assert!(
                (e.width - EDITOR_DEFAULT_WIDTH).abs() <= 0.5,
                "empty editor must not take sidebar width, width={:.1}",
                e.width
            );
        });

        // 恢复文件（非空）后继续验证分摊数学。
        cx.update(|window, cx| {
            let cached = cx.new(|cx| {
                let mut state = InputState::new(window, cx).multi_line(true);
                state.set_value("hello\n", window, cx);
                state
            });
            editor.update(cx, |editor, cx| {
                editor.restore_file_from_cache(&info, cached, window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        editor.update(cx, |e, cx| {
            e.width = 680.0;
            // 收起侧边栏：delta = -280（侧边栏变窄）→ 编辑器 +140。
            e.follow_sidebar_width(-280.0, 10_000.0, 0, cx);
            assert!(
                (e.width - 820.0).abs() <= 0.5,
                "collapse must share half with editor, width={:.1}",
                e.width
            );
            // 展开侧边栏：对称让回一半，来回切换可完全复原。
            e.follow_sidebar_width(280.0, 10_000.0, 0, cx);
            assert!(
                (e.width - 680.0).abs() <= 0.5,
                "expand must symmetrically give back, width={:.1}",
                e.width
            );
            // 上限：侧边栏收起时也不能把主区挤到 MAIN_AREA_MIN_WIDTH 以下。
            e.width = 680.0;
            e.follow_sidebar_width(-280.0, 700.0, 0, cx);
            assert!(
                (e.width - 700.0).abs() <= 0.5,
                "must respect limit, width={:.1}",
                e.width
            );
            // 最小宽度：侧边栏大幅变宽时编辑器不会缩到 200 以下。
            e.follow_sidebar_width(5000.0, 10_000.0, 0, cx);
            assert!(
                (e.width - EDITOR_MIN_WIDTH).abs() <= 0.5,
                "must respect min width, width={:.1}",
                e.width
            );
        });

        // 显隐动画：宽度立即写为目标值（基准），渲染层插值由 panel 动画槽驱动。
        editor.update(cx, |e, cx| {
            e.width = 680.0;
            e.follow_sidebar_width(-280.0, 10_000.0, 300, cx);
            assert!((e.width - 820.0).abs() <= 0.5, "width is the target");
            assert!(
                (e.panel_anim_start - 680.0).abs() <= 0.5
                    && (e.panel_anim_end - 820.0).abs() <= 0.5
                    && e.panel_anim_ms == 300,
                "animated branch must record start/end/ms, got {:.1}->{:.1} {}ms",
                e.panel_anim_start,
                e.panel_anim_end,
                e.panel_anim_ms
            );
        });

        // 拖拽（ms == 0）：立即结算且不记录动画（起止相等），保证 1:1 跟手；
        // 同时不动 panel epoch，避免之后拖回旧目标时重播一次过期动画。
        editor.update(cx, |e, cx| {
            e.width = 680.0;
            e.panel_anim_epoch = 0;
            e.follow_sidebar_width(100.0, 10_000.0, 0, cx);
            assert!(
                (e.width - 630.0).abs() <= 0.5,
                "drag must share half, width={:.1}",
                e.width
            );
            assert!(
                (e.panel_anim_start - e.panel_anim_end).abs() <= 0.5,
                "immediate path must not record an animation"
            );
            assert_eq!(e.panel_anim_epoch, 0, "immediate path must not bump epoch");
        });
    }

    /// 首个文件打开时编辑器默认与终端区域平分可用宽度（代码与 markdown
    /// 走同一条打开路径）；之后再打开文件、恢复（切标签页组）都不重新平分。
    #[gpui::test]
    fn editor_opens_at_half_of_available_width(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct Host(gpui::Entity<Editor>);
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
            }
        }
        let (host, cx) =
            cx.add_window_view(|window, cx| Host(cx.new(|cx| Editor::new(window, cx))));
        let editor = host.read_with(cx, |h, _| h.0.clone());
        // AppWindow 每帧下发：窗口 1600 − 侧边栏占位 280 = 1320 可用；
        // 主区最小宽 320 → 窗口跟随上限 1000。
        editor.update(cx, |e, _| {
            e.set_available_width(1320.0);
            e.set_window_follow_limit(1000.0);
        });

        let open = |editor: &gpui::Entity<Editor>,
                    cx: &mut gpui::VisualTestContext,
                    id: &str,
                    live: bool| {
            with_lsp_disabled(|| {
                cx.update(|window, cx| {
                    editor.update(cx, |editor, cx| {
                        editor.open_file_with_content(
                            OpenFileRequest {
                                tab_id: id.to_string(),
                                path_str: id.to_string(),
                                content: "hello\n".to_string(),
                                path: PathBuf::from(id),
                                ssh_config: None,
                                encoding: FileEncoding::Utf8,
                                read_only: false,
                                is_loading: false,
                                live_mode: live,
                            },
                            window,
                            cx,
                        );
                    });
                });
            });
        };

        // 首个文件（markdown live）：与终端平分 1320 → 660，展开动画 0 → 660。
        open(&editor, cx, "notes.md", true);
        editor.update(cx, |e, _| {
            assert!(
                (e.width - 660.0).abs() <= 0.5,
                "first open must split available width in half, width={:.1}",
                e.width
            );
            assert!(
                e.panel_anim_start.abs() <= 0.5 && (e.panel_anim_end - e.width).abs() <= 0.5,
                "open animation must run 0 → half width, got {:.1}->{:.1}",
                e.panel_anim_start,
                e.panel_anim_end
            );
        });

        // 用户拖拽到 900 后打开第二个文件（普通代码）：不重新平分。
        editor.update(cx, |e, _| e.width = 900.0);
        open(&editor, cx, "main.rs", false);
        editor.update(cx, |e, _| {
            assert!(
                (e.width - 900.0).abs() <= 0.5,
                "later opens must keep the user width, width={:.1}",
                e.width
            );
        });

        // 恢复（切标签页组/文件树）保留当前宽度，不因「瞬时为空」重新平分。
        let state = editor.update(cx, |e, cx| e.save_to_file_tree_state(cx));
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.restore_from_file_tree_state(state, window, cx)
            });
        });
        editor.update(cx, |e, _| {
            assert!(
                (e.width - 900.0).abs() <= 0.5,
                "restore must keep the current width, width={:.1}",
                e.width
            );
        });

        // 钳制：窄窗口不低于最小宽度，宽窗口不超过「主区最小宽」给的上限。
        editor.update(cx, |e, _| {
            e.set_available_width(300.0);
            e.set_window_follow_limit(0.0);
            e.apply_open_split_width();
            assert!(
                (e.width - EDITOR_MIN_WIDTH).abs() <= 0.5,
                "narrow window must clamp to min width, width={:.1}",
                e.width
            );
            e.set_available_width(3000.0);
            e.set_window_follow_limit(1000.0);
            e.apply_open_split_width();
            assert!(
                (e.width - 1000.0).abs() <= 0.5,
                "wide window must respect the main area min width, width={:.1}",
                e.width
            );
        });
    }

    /// 回归：恢复（切标签页组/文件树）后不得残留面板宽度动画与 tab 栏 pad 动画。
    ///
    /// 恢复期间 `open_anim_epoch` 不 bump、`sidebar_epoch` 也不变，pad 的三条
    /// 同步路径都不进；残留的旧起点会在下次渲染重播一次滑动动画（用户可见：
    /// 文件 tab 从中间滑到左侧、终端整体左移）。
    #[gpui::test]
    fn restore_does_not_replay_stale_animations(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
                gpui::div()
                    .size_full()
                    .flex()
                    .flex_row()
                    .child(self.editor.clone())
                    .child(gpui::div().flex_1())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let info = EditorOpenFileInfo {
            id: "a.txt".into(),
            path: "a.txt".into(),
            label: "a.txt".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("hello\n".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        let open_one = |editor: &gpui::Entity<Editor>, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let cached = cx.new(|cx| {
                    let mut state = InputState::new(window, cx).multi_line(true);
                    state.set_value("hello\n", window, cx);
                    state
                });
                editor.update(cx, |editor, cx| {
                    editor.restore_file_from_cache(&info, cached, window, cx);
                });
            });
            cx.refresh().unwrap();
            cx.run_until_parked();
        };

        open_one(&editor, cx);
        // 造出「残留旧动画 + 已播完的 pad 动画」：面板槽指向一个过期的目标，
        // pad 槽带着非零 epoch 与旧起点。
        editor.update(cx, |e, _| {
            e.panel_anim_epoch = 7;
            e.panel_anim_start = 100.0;
            e.panel_anim_end = 900.0;
            e.panel_anim_ms = 300;
            e.tab_bar_pad_epoch = 5;
            e.tab_bar_pad_start = 124.0;
            e.tab_bar_pad_end = 2.0;
            e.tab_bar_pad_duration_ms = 300;
        });

        // 走真实的「保存 → 恢复」链路（切标签页组/文件树所走的那条）。
        let state = editor.update(cx, |e, cx| e.save_to_file_tree_state(cx));
        assert!(
            state.open_files_info.len() == 1,
            "save must capture the open file"
        );
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.restore_from_file_tree_state(state, window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();

        editor.update(cx, |e, _| {
            assert_eq!(
                e.panel_anim_epoch, 0,
                "restore must reset the panel width animation slot"
            );
            assert!(
                (e.panel_anim_start - e.panel_anim_end).abs() <= 0.5,
                "restore must pin the panel slot to the current width, got {:.1}->{:.1}",
                e.panel_anim_start,
                e.panel_anim_end
            );
            assert!(
                (e.panel_anim_end - e.width).abs() <= 0.5,
                "panel slot must target the restored width, got {:.1} vs {:.1}",
                e.panel_anim_end,
                e.width
            );
            assert!(
                e.tab_bar_pad_snap_request,
                "restore must request a static tab bar pad sync"
            );
        });

        // 消费请求：取走即清除，且重复调用不再触发。
        assert!(
            editor.update(cx, |e, _| e.take_tab_bar_pad_snap_request()),
            "first take must observe the request"
        );
        assert!(
            !editor.update(cx, |e, _| e.take_tab_bar_pad_snap_request()),
            "request must be cleared after being taken"
        );
    }

    /// 恢复请求只能把 pad 静态对齐到目标值；目标由「编辑器空满 × 侧边栏显隐」
    /// 决定，恢复后若编辑器为空则不应写任何 pad 状态（AppWindow 侧有对应守卫）。
    #[gpui::test]
    fn snap_request_clears_when_editor_empty(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
        });
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            struct Host {
                editor: gpui::Entity<Editor>,
            }
            impl gpui::Render for Host {
                fn render(
                    &mut self,
                    _: &mut Window,
                    _: &mut Context<Self>,
                ) -> impl gpui::IntoElement {
                    gpui::div().size_full().child(self.editor.clone())
                }
            }
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());

        // 空编辑器恢复：请求仍会被消费（不滞留），但 AppWindow 不会写 pad。
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.restore_from_file_tree_state(
                    FileTreeEditorState {
                        open_files_info: Vec::new(),
                        cached_editor_states: HashMap::new(),
                        cached_diff_views: HashMap::new(),
                        cached_lsp_sessions: HashMap::new(),
                        active_file_id: None,
                    },
                    window,
                    cx,
                );
            });
        });
        assert!(
            editor.update(cx, |e, _| e.take_tab_bar_pad_snap_request()),
            "request must be raised even for an empty restore"
        );
        assert!(
            !editor.update(cx, |e, _| e.take_tab_bar_pad_snap_request()),
            "request must be cleared after being taken"
        );
    }

    #[test]
    fn detect_line_ending_lf() {
        assert_eq!(LineEnding::detect("line1\nline2\n"), LineEnding::Unix);
        // 无换行 → 平台默认
        assert_eq!(LineEnding::detect("hello world"), platform_default_eol());
    }

    #[test]
    fn detect_line_ending_crlf() {
        assert_eq!(
            LineEnding::detect("line1\r\nline2\r\n"),
            LineEnding::Windows
        );
        // 混合换行：以第一个换行符为准
        assert_eq!(
            LineEnding::detect("first\r\nsecond\nthird"),
            LineEnding::Windows
        );
        assert_eq!(
            LineEnding::detect("first\nsecond\r\nthird"),
            LineEnding::Unix
        );
    }

    #[test]
    fn status_position_percent_top_bot() {
        assert_eq!(Editor::format_status_position(140, 27, 174), "81% 141:28");
        assert_eq!(Editor::format_status_position(0, 0, 174), "Top 1:1");
        assert_eq!(Editor::format_status_position(173, 27, 174), "Bot 174:28");
        assert_eq!(Editor::format_status_position(0, 0, 1), "Top 1:1");
    }

    #[test]
    fn normalize_line_endings_unix() {
        assert_eq!(
            normalize_line_endings("a\r\nb\nc", LineEnding::Unix),
            "a\nb\nc"
        );
        // 无任何换行
        assert_eq!(normalize_line_endings("plain", LineEnding::Unix), "plain");
    }

    #[test]
    fn normalize_line_endings_windows() {
        // 编辑器中已含 CRLF：不能双份转换（\r\r\n）
        assert_eq!(
            normalize_line_endings("a\r\nb\nc", LineEnding::Windows),
            "a\r\nb\r\nc"
        );
        assert_eq!(
            normalize_line_endings("a\nb\nc", LineEnding::Windows),
            "a\r\nb\r\nc"
        );
    }

    #[test]
    fn content_matches_baseline_line_ending_rules() {
        // 完全一致：不论 live 与否。
        assert!(content_matches_baseline("a\nb", "a\nb", false));
        assert!(content_matches_baseline("a\r\nb", "a\r\nb", true));
        // 普通编辑器：行尾不同是真实差异（保存会按原风格写回）。
        assert!(!content_matches_baseline("a\nb", "a\r\nb", false));
        // live：模型剥 `\r`，行尾差异不算修改；真实内容差异仍算。
        assert!(content_matches_baseline("a\nb", "a\r\nb", true));
        assert!(content_matches_baseline("a\r\nb\r\n", "a\nb\n", true));
        assert!(!content_matches_baseline("a\nX\nb", "a\r\nb", true));
    }

    /// 零分配的忽略-`\r` 比较必须与旧的「两侧各造一份去 `\r` 副本」完全等价。
    ///
    /// 旧的 `text.replace('\r', "") == original.replace('\r', "")` 是这条规则
    /// 的原始定义；实现改成流式比较后，用随机字节串做差分对照，防止边界
    /// （空串、纯 `\r`、多字节、长度不等）出现语义漂移。
    #[test]
    fn content_matches_baseline_matches_reference_semantics() {
        use crate::utils::alloc_probe::AllocObserver;

        fn reference(text: &str, original: &str, is_live: bool) -> bool {
            text == original || (is_live && text.replace('\r', "") == original.replace('\r', ""))
        }

        // 确定性伪随机：覆盖空串、纯 `\r`、CRLF 混排、多字节与长度不等。
        let alphabet = ["", "\r", "\n", "\r\n", "a", "中", "🎉", "x\r", "\r\ry"];
        let mut state = 0x1234_5678u64;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as usize) % n
        };
        for _ in 0..2000 {
            let mut a = String::new();
            let mut b = String::new();
            for _ in 0..next(7) {
                a.push_str(alphabet[next(alphabet.len())]);
            }
            for _ in 0..next(7) {
                b.push_str(alphabet[next(alphabet.len())]);
            }
            for is_live in [false, true] {
                assert_eq!(
                    content_matches_baseline(&a, &b, is_live),
                    reference(&a, &b, is_live),
                    "diverged for ({a:?}, {b:?}, live={is_live})"
                );
            }
        }

        // 分配口径：live 分支的比较不得构造任何全文副本。
        let text = "line one\r\nline two\r\n".repeat(20_000);
        let original = text.replace("\r\n", "\n");
        // 先跑一次热路径（首次访问线程统计槽）。
        let _ = content_matches_baseline(&text, &original, true);
        let (equal, stats) =
            AllocObserver::scope(|| content_matches_baseline(&text, &original, true));
        assert!(equal, "normalized texts must compare equal");
        assert!(
            stats.bytes < 1024,
            "live baseline compare allocated {} bytes for a {} byte document",
            stats.bytes,
            text.len()
        );
    }

    #[test]
    fn save_text_to_file_local_roundtrip_preserves_crlf() {
        let dir = std::env::temp_dir().join(format!("deepterm-save-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("crlf.txt");
        let original = "a\r\nb\r\nc\r\n";
        let edited = "a\r\nX\nc\r\n"; // 用户编辑混入了 LF
        std::fs::write(&path, original).unwrap();
        let written = save_text_to_file(
            path.to_str().unwrap(),
            None,
            original,
            edited,
            FileEncoding::Utf8,
        )
        .unwrap();
        assert_eq!(written, "a\r\nX\r\nc\r\n");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk, "a\r\nX\r\nc\r\n");
        assert!(!on_disk.contains("\r\r\n"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_text_to_file_local_creates_parent_dirs() {
        let dir =
            std::env::temp_dir().join(format!("deepterm-save-test-{}-parent", std::process::id()));
        let path = dir.join("sub").join("new.txt");
        let written = save_text_to_file(
            path.to_str().unwrap(),
            None,
            "",
            "hello\n",
            FileEncoding::Utf8,
        )
        .unwrap();
        let expected = with_platform_default_eol("hello\n");
        assert_eq!(written, expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_text_to_file_gbk_roundtrip() {
        let dir = std::env::temp_dir().join(format!("deepterm-save-gbk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gbk.txt");
        let written = save_text_to_file(
            path.to_str().unwrap(),
            None,
            "旧基线",
            "你好，世界\n",
            FileEncoding::Gbk,
        )
        .unwrap();
        let expected = with_platform_default_eol("你好，世界\n");
        assert_eq!(written, expected);
        // 磁盘上是 GBK 字节，不足 UTF-8
        let bytes = std::fs::read(&path).unwrap();
        assert_ne!(bytes, "你好，世界\r\n".as_bytes());
        let decoded = crate::editor::encoding::decode_bytes(&bytes);
        assert_eq!(decoded.encoding, FileEncoding::Gbk);
        assert_eq!(decoded.text, expected);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_text_to_file_gbk_unencodable_blocks_save() {
        let err = save_text_to_file(
            "/tmp/never-written.txt",
            None,
            "",
            "emoji: \u{1f600}",
            FileEncoding::Gbk,
        )
        .unwrap_err();
        assert!(err.contains("GBK"));
    }

    #[test]
    fn comparison_reader_accepts_empty_and_rejects_oversized_files() {
        let root = std::env::temp_dir().join(format!(
            "deepterm-comparison-reader-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).expect("create comparison test root");
        let empty = root.join("empty.txt");
        std::fs::write(&empty, b"").expect("write empty file");
        assert_eq!(load_comparison_text(&empty, None).unwrap(), "");

        let oversized = root.join("oversized.txt");
        let file = std::fs::File::create(&oversized).expect("create sparse oversized file");
        file.set_len(MAX_EDITOR_FILE_BYTES as u64 + 1)
            .expect("size sparse oversized file");
        let error = load_comparison_text(&oversized, None).unwrap_err();
        assert!(error.contains("20 MiB"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn preview_does_not_turn_an_existing_pinned_tab_into_a_preview(cx: &mut gpui::TestAppContext) {
        let (editor, _input, cx) = completion_key_fixture(cx, false);
        cx.update(|_, cx| crate::editor::lsp::LspManager::init(cx));
        editor.update(cx, |editor, cx| editor.clear(cx));
        let root =
            std::env::temp_dir().join(format!("deepterm-preview-pinned-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create preview test root");
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        let c = root.join("c.txt");
        for path in [&a, &b, &c] {
            std::fs::write(path, b"text").expect("write preview test file");
        }
        let a_id = Editor::local_tab_id(&a);
        let b_id = Editor::local_tab_id(&b);
        let c_id = Editor::local_tab_id(&c);
        let open = |path: PathBuf, preview: bool, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    if preview {
                        editor.preview_local_file(path, window, cx);
                    } else {
                        editor.open_file(path, window, cx);
                    }
                });
            });
            cx.run_until_parked();
        };

        open(a.clone(), false, cx);
        open(b, true, cx);
        assert!(editor.read_with(cx, |editor, _| {
            editor.preview_file_id.as_deref() == Some(b_id.as_str())
        }));
        open(a.clone(), true, cx);
        assert!(editor.read_with(cx, |editor, _| editor.preview_file_id.is_none()));

        open(c, true, cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .open_files
                    .iter()
                    .any(|file| file.id.as_ref() == a_id)
            );
            assert_eq!(editor.preview_file_id.as_deref(), Some(c_id.as_str()));
            assert_eq!(editor.active_file_id.as_deref(), Some(c_id.as_str()));
        });
        editor.update(cx, |editor, cx| editor.clear(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    #[gpui::test]
    fn reopening_comparison_uses_new_file_contents(cx: &mut gpui::TestAppContext) {
        let (editor, _input, cx) = completion_key_fixture(cx, false);
        let root = std::env::temp_dir().join(format!(
            "deepterm-comparison-reopen-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).expect("create comparison test root");
        let left = root.join("left.txt");
        let right = root.join("right.txt");
        std::fs::write(&left, "left-v1").expect("write left");
        std::fs::write(&right, "right-v1").expect("write right");

        let compare = |left: PathBuf, right: PathBuf, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.open_file_comparison(left, right, None, window, cx);
                });
            });
            cx.run_until_parked();
        };
        compare(left.clone(), right.clone(), cx);
        editor.read_with(cx, |editor, cx| {
            let diff = editor
                .open_files
                .iter()
                .find_map(|file| file.diff())
                .expect("comparison diff");
            assert_eq!(diff.read(cx).comparison_texts(), ("left-v1", "right-v1"));
        });

        std::fs::write(&left, "left-v2").expect("rewrite left");
        std::fs::write(&right, "right-v2").expect("rewrite right");
        compare(left, right, cx);
        editor.read_with(cx, |editor, cx| {
            let comparisons: Vec<_> = editor
                .open_files
                .iter()
                .filter_map(|file| file.diff())
                .collect();
            assert_eq!(comparisons.len(), 1);
            assert_eq!(
                comparisons[0].read(cx).comparison_texts(),
                ("left-v2", "right-v2")
            );
        });
        editor.update(cx, |editor, cx| editor.clear(cx));
        let _ = std::fs::remove_dir_all(root);
    }

    /// 建一个带「可见补全菜单」的 Editor，供 Enter 键位回归用例复用。
    fn completion_key_fixture(
        cx: &mut gpui::TestAppContext,
        show_menu: bool,
    ) -> (
        gpui::Entity<Editor>,
        gpui::Entity<InputState>,
        &mut gpui::VisualTestContext,
    ) {
        let _ = env_logger::builder().is_test(true).try_init();
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
        });
        struct Host {
            editor: gpui::Entity<Editor>,
        }
        impl gpui::Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div().size_full().child(self.editor.clone())
            }
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |editor, _| editor.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |host, _| host.editor.clone());

        let info = EditorOpenFileInfo {
            id: "a.rs".into(),
            path: "a.rs".into(),
            label: "a.rs".into(),
            ssh_config: None,
            is_loading: false,
            original_content: Some("pri".to_string()),
            encoding: FileEncoding::Utf8,
            read_only: false,
            dirty: false,
            diff_repo: None,
        };
        cx.update(|window, cx| {
            let cached = cx.new(|cx| {
                let mut state = InputState::new(window, cx)
                    .code_editor("rust")
                    .multi_line(true);
                state.set_value("pri", window, cx);
                state
            });
            editor.update(cx, |editor, cx| {
                editor.restore_file_from_cache(&info, cached, window, cx);
            });
        });
        let input = editor.read_with(cx, |editor, _| editor.open_files[0].editor_state.clone());

        input.update(cx, |state, _| {
            state.selected_range = (3..3).into();
        });
        editor.update(cx, |editor, cx| {
            editor.active_file_id = Some(info.id.clone());
            let owner = input.entity_id();
            let uri = lsp_types::Url::parse("file:///a.rs").unwrap();
            if show_menu {
                input.update(cx, |state, _| {
                    assert!(
                        editor.completion.show_for_test(
                            state,
                            owner,
                            uri,
                            vec![lsp_types::CompletionItem {
                                label: "println".into(),
                                kind: Some(lsp_types::CompletionItemKind::FUNCTION),
                                ..Default::default()
                            }],
                            3,
                        ),
                        "前置：补全菜单必须可见"
                    );
                });
            } else {
                // 无菜单时也要设置 owner/uri，确保 completion 只是不可见，
                // 而不是因为状态缺失被动跳过。
                editor.completion.show_none_for_test(owner, uri);
            }
        });

        cx.update(|window, cx| {
            input.update(cx, |state, cx| {
                state.focus_handle.clone().focus(window, cx);
            });
        });
        // 生成一帧：`EditorInput` 的键位上下文必须带上 `showing_completions`。
        let _ = cx.refresh();
        (editor, input, cx)
    }

    /// 回归：真实 `Editor` 渲染树里，补全列表与独立文档窗都必须画出；
    /// 同时覆盖光标位于文档末尾（EOF，无结尾换行）的常见输入场景。
    #[gpui::test]
    fn completion_menu_with_docs_paints_at_document_end_in_editor_tree(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        let owner = input.entity_id();
        let uri = lsp_types::Url::parse("file:///a.rs").unwrap();
        editor.update(&mut *cx, |editor, cx| {
            input.update(cx, |state, cx| {
                let markdown = cx.new(|cx| {
                    crate::editor::markdown::Markdown::new("```rust\nfn println()\n```", cx)
                });
                assert!(editor.completion.show_for_test(
                    state,
                    owner,
                    uri,
                    vec![lsp_types::CompletionItem {
                        label: "println".into(),
                        kind: Some(lsp_types::CompletionItemKind::FUNCTION),
                        documentation: Some(lsp_types::Documentation::String(
                            "```rust\nfn println()\n```".into(),
                        )),
                        ..Default::default()
                    }],
                    3,
                ));
                state.set_completion_candidate_documentation(1, None, Some(markdown));
                cx.notify();
            });
            cx.notify();
        });
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let (list, doc) = input.read_with(cx, |state, _| {
            assert!(
                state.completion_menu().is_some(),
                "menu snapshot must stay visible"
            );
            assert!(
                state.completion_list_bounds().is_some(),
                "completion list must be laid out at document end"
            );
            (
                state.completion_list_bounds().expect("list bounds"),
                state
                    .completion_documentation_bounds()
                    .expect("documentation window must be laid out"),
            )
        });
        assert!(
            doc.origin.x >= list.origin.x + list.size.width
                || doc.origin.x + doc.size.width <= list.origin.x,
            "documentation window must sit beside the list: list={list:?}, doc={doc:?}"
        );
        assert!(
            list.size.height < px(60.0),
            "list must contain only candidate rows: {list:?}"
        );
    }

    /// `:` 面板：输入行号回车，应该跳转并自动关闭。
    #[gpui::test]
    fn ex_command_panel_goto_line(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("one\ntwo\nthree", cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        assert!(
            editor.read_with(&*cx, |editor, _| editor.ex_command_panel.is_some()),
            "`: ` 应打开命令行面板"
        );
        let _ = cx.refresh();

        cx.simulate_keystrokes("2");
        cx.simulate_keystrokes("enter");

        assert!(
            editor.read_with(&*cx, |editor, _| editor.ex_command_panel.is_none()),
            "执行后命令行面板应关闭"
        );
        assert_eq!(
            input.read_with(cx, |state, _| state.cursor()),
            4,
            "`:2` 应跳到第二行行首"
        );
    }

    /// 直接执行 Ex 命令的回归：跳转、范围删除、替换、排序。
    #[gpui::test]
    fn ex_commands_edit_and_jump(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        cx.update(|window, cx| {
            input.update(cx, |state, cx| state.set_text("one\ntwo\nthree", cx));
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("2", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.cursor()),
            4,
            ":2 应跳到第 2 行行首"
        );

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("$", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.cursor()),
            8,
            ":$ 应跳到末行行首"
        );

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("%s/o/0/g", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "0ne\ntw0\nthree"
        );

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("1,2d", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "three"
        );

        cx.update(|window, cx| {
            input.update(cx, |state, cx| state.set_text("c\na\nb", cx));
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("sort", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "a\nb\nc"
        );
    }

    /// 状态栏 Vim 徽章/快捷键切换：Linux 默认关闭时应能一键开启。
    #[gpui::test]
    fn toggle_vim_from_status_bar(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        cx.update(|_, cx| crate::settings::SettingsStore::init_for_test(cx));
        assert!(!cx.update(|_, cx| crate::editor::vim::enabled(cx)));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.toggle_vim(window, cx));
        });
        assert!(cx.update(|_, cx| crate::editor::vim::enabled(cx)));
        assert!(input.read_with(cx, |state, _| state.vim.is_some()));

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.toggle_vim(window, cx));
        });
        assert!(!cx.update(|_, cx| crate::editor::vim::enabled(cx)));
        assert!(input.read_with(cx, |state, _| state.vim.is_none()));
    }

    /// 真实按 `:` 应打开 Ex 面板（而不是只验证键位表解析）。
    #[gpui::test]
    fn colon_key_opens_ex_panel(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("one", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        let focus = input.read_with(&*cx, |state, _| state.focus_handle.clone());
        cx.update(|window, cx| focus.focus(window, cx));
        cx.simulate_keystrokes(":");
        assert!(
            editor.read_with(&*cx, |editor, _| editor.ex_command_panel.is_some()),
            "Vim Normal 下按 : 应打开 Ex 面板"
        );
    }

    /// `:normal` 通过面板执行，并在关闭后把按键派发给编辑区。
    #[gpui::test]
    fn ex_normal_runs_via_panel(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| state.set_text("abc", cx));
        input.update(&mut *cx, |state, _| {
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                if let Some(panel) = editor.ex_command_panel.as_ref() {
                    panel.update(cx, |panel, cx| {
                        panel.set_input("normal x", window, cx);
                    });
                }
            });
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let _ = cx.refresh();
        let _ = cx.refresh();
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "bc",
            ":normal x 应删除光标处字符"
        );
    }

    /// `:normal` 支持 `f`/`t` 的 pending 字符。
    #[gpui::test]
    fn ex_normal_pending_char(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("abxc", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                if let Some(panel) = editor.ex_command_panel.as_ref() {
                    panel.update(cx, |panel, cx| {
                        panel.set_input("normal fxx", window, cx);
                    });
                }
            });
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "abc"
        );
    }

    /// `:normal` 支持操作符键序列（`dd`）。
    #[gpui::test]
    fn ex_normal_operator_sequence(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("abc\ndef", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                if let Some(panel) = editor.ex_command_panel.as_ref() {
                    panel.update(cx, |panel, cx| {
                        panel.set_input("normal dd", window, cx);
                    });
                }
            });
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "def"
        );
    }

    /// `:normal` 行范围：每行执行一次，插入文本后自动回 Normal。
    #[gpui::test]
    fn ex_normal_range_applies_to_each_line(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("a\nb\nc", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                if let Some(panel) = editor.ex_command_panel.as_ref() {
                    panel.update(cx, |panel, cx| {
                        panel.set_input("1,2normal A!", window, cx);
                    });
                }
            });
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "a!\nb!\nc"
        );
    }

    /// `:g/pat/normal`：匹配行逐行执行普通模式命令。
    #[gpui::test]
    fn ex_global_normal(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("a1\nb2\na3", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|_, cx| {
            crate::settings::SettingsStore::init_for_test(cx);
            crate::settings::SettingsStore::update_user(cx, |content| {
                content.vim.enabled = true;
            });
            crate::keymap::reload(cx);
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                if let Some(panel) = editor.ex_command_panel.as_ref() {
                    panel.update(cx, |panel, cx| {
                        panel.set_input("g/^b/normal A!", window, cx);
                    });
                }
            });
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "a1\nb2!\na3"
        );
    }

    /// Visual 打开 `:` 时预填 `'<,'>`。
    #[gpui::test]
    fn ex_visual_panel_prefills_range(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("one\ntwo", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
            if let Some(vim) = state.vim.as_mut() {
                vim.mode = crate::editor::vim::VimMode::Visual;
            }
            state.selected_range = (0..3).into();
        });
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let value = editor.read_with(&*cx, |editor, cx| {
            editor
                .ex_command_panel
                .as_ref()
                .map(|panel| panel.read(cx).input.read(cx).value().to_string())
        });
        assert_eq!(value.as_deref(), Some("'<,'>"));
    }

    /// `:g` / `:v` 全局命令。
    #[gpui::test]
    fn ex_global_and_invert(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| state.set_text("a1\nb2\na3", cx));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("g/^a/d", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "b2\n"
        );

        input.update(&mut *cx, |state, cx| state.set_text("a1\nb2\na3", cx));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("v/^a/d", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "a1\na3"
        );

        input.update(&mut *cx, |state, cx| state.set_text("foo\nbar\nfoo", cx));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(
                    editor
                        .execute_ex_command("g/^foo/s/foo/XX/", window, cx)
                        .is_ok()
                );
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "XX\nbar\nXX"
        );

        let message = cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                match editor.execute_ex_command("g/zzz/d", window, cx).unwrap() {
                    crate::editor::ex_command::ExOutcome::Message(message) => message,
                    _ => panic!("no match should report a message"),
                }
            })
        });
        assert!(message.contains("Pattern not found"));
    }

    /// Visual 选区 `:'<,'>` 范围。
    #[gpui::test]
    fn ex_visual_range_deletes_selection_lines(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| {
            state.set_text("one\ntwo\nthree", cx);
            state.vim = Some(crate::editor::vim::VimState::default());
            if let Some(vim) = state.vim.as_mut() {
                vim.mode = crate::editor::vim::VimMode::VisualLine;
            }
            state.selected_range = (0..4).into();
        });
        cx.update(|window, cx| {
            _editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("'<,'>d", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "two\nthree"
        );
    }

    /// 端到端复现用户现场：从一个**子目录**打开 md，同目录图片必须能加载。
    ///
    /// 这条走的是真实入口 `open_file`（→ `open_local_file_inner` →
    /// `open_file_with_content` → live tab），而不是直接构造
    /// `LiveMarkdownView`：用户报告的「同目录图片也找不到」只可能出在这条
    /// 链路上（例如 `doc_path` 没传、或传成了目录）。
    #[gpui::test]
    fn opening_md_from_subdir_loads_same_dir_images(cx: &mut gpui::TestAppContext) {
        let (_editor, _input, cx) = completion_key_fixture(cx, false);
        // `open_file` 会顺带接语言服务器，需要这个全局。
        cx.update(|_window, cx| crate::editor::lsp::LspManager::init(cx));
        // 子目录布局：<tmp>/docs/<uniq>/note.md + 同目录 icon.png。
        // 必须落在系统临时目录：写进仓库的 `docs/` 会在测试崩溃时留下垃圾。
        let root = std::env::temp_dir()
            .join(format!("deepterm-md-image-e2e-{}", std::process::id()))
            .join("docs");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("icon.png"), crate::editor::md_image::tests::PNG).unwrap();
        let doc = root.join("note.md");
        std::fs::write(&doc, "![icon](icon.png)\n").unwrap();

        let editor = _editor.clone();
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| e.open_file(doc.clone(), window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let ready = editor.read_with(cx, |editor, cx| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.path == doc.to_string_lossy())
                .expect("md tab must be open");
            // md 默认走 live tab
            let live = file.live().expect("md must open as live tab");
            let cache = live.read(cx).image_cache_entity();
            cache.read(cx).ready_count()
        });
        assert_eq!(ready, 1, "same-dir image must load after open_file()");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 旧会话里没有 `#live` 后缀的 md tab：恢复后必须规范化成 live。
    ///
    /// 只读预览时代的 id 就是不带后缀的 md 路径。删掉预览后这类 id 若原样
    /// 恢复，会退化成代码编辑器（看到 `![](a.png)` 源码），而且 `open_files`
    /// 与标签栏/LSP 会各自持有一份不同的 id。
    #[gpui::test]
    fn opening_md_always_uses_live_editor(cx: &mut gpui::TestAppContext) {
        let (_editor, _input, cx) = completion_key_fixture(cx, false);
        cx.update(|_window, cx| crate::editor::lsp::LspManager::init(cx));

        let dir = std::env::temp_dir().join(format!(
            "deepterm-md-live-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("note.md");
        std::fs::write(&doc, "# hi\n\n![i](icon.png)\n").unwrap();
        std::fs::write(dir.join("icon.png"), crate::editor::md_image::tests::PNG).unwrap();

        cx.update(|window, cx| {
            _editor.update(cx, |e, cx| e.open_file(doc.clone(), window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        _editor.read_with(cx, |editor, cx| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.path == doc.to_string_lossy())
                .expect("md tab must exist");
            let live = file.live().expect("md must open in the live editor");
            assert!(
                file.id.as_ref().ends_with("#live"),
                "md tab id must carry the live suffix: {}",
                file.id
            );
            let cache = live.read(cx).image_cache_entity();
            assert_eq!(
                cache.read(cx).ready_count(),
                1,
                "same-dir image must load in the live editor"
            );
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live Markdown 链接点击：相对路径代码位置 `file.rs:3:2` 打开代码文件并
    /// 跳到行列；`other.md#sec` 打开 live 标签并在异步加载完成后应用标题锚点。
    ///
    /// 同时回归订阅回调：必须走 `subscribe_in` 把窗口传进 `on_live_link_click`，
    /// 不能在回调里重入 `weak.update_in`（曾因缺 Window / 重入 Editor 崩溃）。
    #[gpui::test]
    fn live_link_click_opens_local_code_line_and_markdown_anchor(cx: &mut gpui::TestAppContext) {
        let (editor, _input, cx) = completion_key_fixture(cx, false);
        cx.update(|_, cx| crate::editor::lsp::LspManager::init(cx));

        let root = std::env::temp_dir().join(format!(
            "deepterm-live-link-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let doc = root.join("main.md");
        let code = root.join("code.rs");
        let other = root.join("other.md");
        std::fs::write(
            &doc,
            "# Main\n\n[code](code.rs:3:2) [other](other.md#sec)\n",
        )
        .unwrap();
        std::fs::write(&code, "l1\nl2\nl3\n").unwrap();
        std::fs::write(&other, "# Sec\n\nhello\n").unwrap();

        cx.update(|window, cx| {
            editor.update(cx, |e, cx| e.open_file(doc.clone(), window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let main_live = editor.read_with(cx, |editor, _cx| {
            editor
                .open_files
                .iter()
                .find(|f| f.path == doc.to_string_lossy())
                .and_then(|f| f.live())
                .cloned()
                .expect("main.md must open as live tab")
        });

        // 1) 代码位置链接：打开 code.rs 并跳到第 3 行第 2 列。
        cx.update(|_, cx| {
            main_live.update(cx, |_, cx| {
                cx.emit(crate::editor::markdown_live::LiveViewEvent::LinkClick(
                    "code.rs:3:2".to_string(),
                ));
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        editor.read_with(cx, |editor, cx| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.path == code.to_string_lossy())
                .expect("code.rs must be opened by the link");
            let state = file.editor_state.read(cx);
            assert!(
                !file.is_loading,
                "code.rs load must complete before asserting jump"
            );
            assert_eq!(
                state.selected_range.start, 7,
                "第 3 行第 2 列 = 字节偏移 7（l1\\nl2\\n + 1）"
            );
            assert!(state.selected_range.is_empty(), "跳转后应是折叠光标");
        });

        // 2) Markdown 标题锚点：异步打开 other.md 后跳到 `# Sec`（第 0 行）。
        cx.update(|_, cx| {
            main_live.update(cx, |_, cx| {
                cx.emit(crate::editor::markdown_live::LiveViewEvent::LinkClick(
                    "other.md#sec".to_string(),
                ));
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        editor.read_with(cx, |editor, cx| {
            let file = editor
                .open_files
                .iter()
                .find(|f| f.path == other.to_string_lossy())
                .expect("other.md must be opened by the link");
            assert!(
                !file.is_loading,
                "other.md load must complete before asserting anchor"
            );
            let live = file.live().expect("markdown target must be a live tab");
            assert_eq!(
                live.read(cx).cursor_pos().line,
                0,
                "标题锚点应跳到 # Sec 所在行"
            );
        });

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 面板右上角 `-` 按钮收起编辑器面板；收起后切换/打开文件自动展开。
    #[gpui::test]
    fn editor_collapse_button_collapses_and_switch_expands(cx: &mut gpui::TestAppContext) {
        let (editor, _input, cx) = completion_key_fixture(cx, false);
        cx.refresh().unwrap();
        cx.run_until_parked();
        let button = cx
            .debug_bounds("editor-collapse-button")
            .expect("编辑器面板右上角应有收起按钮");
        assert!(button.size.width > px(10.0));
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        assert!(
            editor.read_with(cx, |e, _| e.is_collapsed()),
            "点击 - 按钮应收起编辑器面板"
        );
        assert!(
            editor.read_with(cx, |e, _| e.panel_anim_end <= 0.5),
            "收起动画目标宽度应为 0"
        );
        // 动画槽清空后渲染目标宽度 0（不依赖测试时钟驱动 with_animation）。
        editor.update(&mut *cx, |e, cx| {
            e.panel_anim_epoch = 0;
            cx.notify();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let panel = cx
            .debug_bounds("editor-panel-width")
            .expect("面板 wrapper 仍存在但宽度为 0");
        assert!(
            panel.size.width <= px(1.0),
            "收起后编辑器面板宽度应为 0，实际 {panel:?}"
        );

        // 通过文件树/标签切换再次激活文件时自动展开。
        let id = editor.read_with(cx, |e, _| e.open_files[0].id.to_string());
        editor.update(&mut *cx, |e, cx| e.switch_to_file(&id, cx));
        cx.refresh().unwrap();
        assert!(
            !editor.read_with(cx, |e, _| e.is_collapsed()),
            "切换文件应自动展开编辑器面板"
        );

        // 再次收起后打开一个全新的文件（新建 tab 路径）同样自动展开。
        cx.update(|_window, cx| crate::editor::lsp::LspManager::init(cx));
        editor.update(&mut *cx, |e, cx| e.collapse_editor(cx));
        cx.refresh().unwrap();
        assert!(editor.read_with(cx, |e, _| e.is_collapsed()));
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.open_file_with_content(
                    OpenFileRequest {
                        tab_id: "b.txt".into(),
                        path_str: "b.txt".into(),
                        content: "plain\n".into(),
                        path: "b.txt".into(),
                        ssh_config: None,
                        encoding: FileEncoding::Utf8,
                        read_only: false,
                        is_loading: false,
                        live_mode: false,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert!(
            !editor.read_with(cx, |e, _| e.is_collapsed()),
            "打开新文件应自动展开编辑器面板"
        );
    }

    /// `:e!` 异步从磁盘重载。
    #[gpui::test]
    fn ex_reload_is_async(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        let path =
            std::env::temp_dir().join(format!("deepterm-ex-reload-{}.txt", std::process::id()));
        std::fs::write(&path, "disk").unwrap();
        editor.update(&mut *cx, |editor, cx| {
            let file = editor.open_files.first_mut().unwrap();
            file.path = path.to_string_lossy().to_string();
            file.original_content = "old".into();
            file.dirty = false;
            file.editor_state.update(cx, |state, cx| {
                state.set_text("old", cx);
            });
        });
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("e!", window, cx).is_ok());
            });
        });
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "disk"
        );
        let _ = std::fs::remove_file(path);
    }

    /// `:!` 与范围过滤。
    #[cfg(unix)]
    #[gpui::test]
    fn ex_shell_command_and_filter(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        let message = cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                match editor.execute_ex_command("!printf hi", window, cx).unwrap() {
                    crate::editor::ex_command::ExOutcome::Message(message) => message,
                    _ => panic!("shell command should return output"),
                }
            })
        });
        assert!(message.contains("hi"));

        input.update(&mut *cx, |state, cx| state.set_text("abc\ndef", cx));
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(
                    editor
                        .execute_ex_command("1!sed s/a/A/", window, cx)
                        .is_ok()
                );
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "Abc\ndef"
        );
    }

    /// `:` 面板的历史记录：执行过的命令可用 ↑ 召回。
    #[gpui::test]
    fn ex_command_panel_history(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| state.set_text("one\ntwo", cx));
        let _ = cx.refresh();

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.simulate_keystrokes("2");
        cx.simulate_keystrokes("enter");
        assert!(editor.read_with(&*cx, |editor, _| editor.ex_command_panel.is_none()));

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.open_ex_command(&ExCommandLine, window, cx);
            });
        });
        let _ = cx.refresh();
        cx.simulate_keystrokes("up");
        let value = editor.read_with(&*cx, |editor, cx| {
            editor
                .ex_command_panel
                .as_ref()
                .map(|panel| panel.read(cx).input.read(cx).value().to_string())
        });
        assert_eq!(value.as_deref(), Some("2"), "↑ 应召回上一条命令");

        cx.simulate_keystrokes("escape");
        assert!(editor.read_with(&*cx, |editor, _| editor.ex_command_panel.is_none()));
    }

    /// `:y` / `:j` / `:marks` / `:registers`。
    #[gpui::test]
    fn ex_yank_join_marks_and_registers(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, cx| state.set_text("a\nb\nc", cx));

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("1y", window, cx).is_ok());
            });
            let yanked = crate::editor::vim::Registers::global(cx).read(None, cx);
            assert_eq!(yanked, "a\n");
        });

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(editor.execute_ex_command("1j", window, cx).is_ok());
            });
        });
        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "a b\nc"
        );

        cx.update(|_, cx| crate::editor::vim::Marks::global_mut(cx).set('a', 0));
        let message = cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                match editor.execute_ex_command("marks", window, cx).unwrap() {
                    crate::editor::ex_command::ExOutcome::Message(message) => message,
                    _ => panic!("marks should return a message"),
                }
            })
        });
        assert!(message.contains('a'), "{message}");

        let message = cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                match editor.execute_ex_command("registers", window, cx).unwrap() {
                    crate::editor::ex_command::ExOutcome::Message(message) => message,
                    _ => panic!("registers should return a message"),
                }
            })
        });
        assert!(message.contains('a'), "{message}");
    }

    /// `:set nu` / `:set rnu` / `:set ic` 应该落到当前编辑器状态。
    #[gpui::test]
    fn ex_set_options_apply(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, false);
        input.update(&mut *cx, |state, _| {
            state.vim = Some(crate::editor::vim::VimState::default());
        });
        cx.update(|window, cx| {
            _editor.update(cx, |editor, cx| {
                assert!(
                    editor
                        .execute_ex_command("set nu rnu ic", window, cx)
                        .is_ok()
                );
            });
        });
        input.read_with(cx, |state, _| {
            assert!(state.mode.line_number());
            let vim = state.vim.as_ref().expect("vim state");
            assert!(vim.relative_line_numbers);
            assert!(vim.ignore_case);
        });
    }

    /// 回归：补全菜单可见时按 Enter，不能同时插入换行。
    ///
    /// 走**真实**的 `Editor` 渲染树与击键派发：`CompletionConfirm` 和
    /// `editor::Enter` 会同时匹配，前者必须 `stop_propagation()` 并消费掉
    /// 这次按键，否则用户看到的就是「确认补全后又多了一行」。
    #[gpui::test]
    fn enter_confirming_completion_does_not_insert_newline(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, true);
        cx.simulate_keystrokes("enter");

        let text = input.read_with(cx, |state, _| state.text().to_string());
        assert_eq!(
            text, "println",
            "Enter 只能确认补全，不能再触发 editor::Enter 插入换行"
        );
        assert!(
            input.read_with(cx, |state, _| state.completion_menu().is_none()),
            "确认后菜单快照必须清掉"
        );
    }

    /// 回归：补全菜单可见时按 Shift+Enter 必须**换行**，不能插入候选。
    ///
    /// 之前 `shift-enter` 也绑到 `CompletionConfirm`，用户想换行却被塞进
    /// 一条候选。Zed/VSCode 里 Shift+Enter 只换行（把菜单收掉）。
    #[gpui::test]
    fn shift_enter_while_completion_visible_inserts_newline(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, true);
        cx.simulate_keystrokes("shift-enter");

        let text = input.read_with(cx, |state, _| state.text().to_string());
        assert_eq!(
            text, "pri\n",
            "Shift+Enter 必须换行，不能把候选插进来（实际文本 {text:?}）"
        );
        assert!(
            input.read_with(cx, |state, _| state.completion_menu().is_none()),
            "换行后补全菜单必须收起"
        );
    }

    /// 回归：候选区间起点越过光标（例如 3..3 光标在 3 后一字节）时，
    /// 确认必须退回当前词区间，不能在光标后/下一行插入补全。
    #[gpui::test]
    fn completion_range_past_cursor_is_clamped(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, true);
        editor.update(&mut *cx, |editor, _| {
            editor.completion.break_selected_range_for_test(4..4);
        });

        cx.simulate_keystrokes("enter");

        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "println",
            "越过光标的候选区间必须退回当前词，不能把补全写到下一个位置"
        );
    }

    /// 回归：函数补全必须按 snippet 展开成 `foo(a)`，并选中第一个参数，
    /// 而不是只插入函数名。
    #[gpui::test]
    fn function_snippet_completion_inserts_parentheses_and_selects_arg(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, input, cx) = completion_key_fixture(cx, true);
        let owner = input.entity_id();
        let uri = lsp_types::Url::parse("file:///a.rs").unwrap();
        editor.update(&mut *cx, |editor, cx| {
            input.update(cx, |state, _| {
                assert!(editor.completion.show_for_test(
                    state,
                    owner,
                    uri,
                    vec![lsp_types::CompletionItem {
                        label: "foo(…)".into(),
                        filter_text: Some("pri".into()),
                        kind: Some(lsp_types::CompletionItemKind::FUNCTION),
                        insert_text_format: Some(lsp_types::InsertTextFormat::SNIPPET),
                        text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                            range: lsp_types::Range::new(
                                lsp_types::Position::new(0, 0),
                                lsp_types::Position::new(0, 3),
                            ),
                            new_text: "foo(${1:a})$0".into(),
                        },)),
                        ..Default::default()
                    }],
                    3,
                ));
            });
        });

        cx.simulate_keystrokes("enter");

        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "foo(a)",
            "函数补全必须带上括号和参数占位符"
        );
        assert_eq!(
            input.read_with(cx, |state, _| (
                state.selected_range.start,
                state.selected_range.end
            )),
            (4, 5),
            "第一个 tabstop 应该选中参数 a"
        );
    }

    /// 回归：补全键的归属编辑器必须真的持有焦点；焦点在编辑区里的其它
    /// 输入框时，不能把候选插进背后的代码编辑器。
    #[gpui::test]
    fn completion_owner_requires_focus(cx: &mut gpui::TestAppContext) {
        let (editor, input, cx) = completion_key_fixture(cx, true);
        let other = cx.update(|window, cx| {
            let other = cx.new(|cx| InputState::new(window, cx).multi_line(true));
            other.update(cx, |state, cx| {
                state.focus_handle.clone().focus(window, cx);
            });
            other
        });

        let owner_focused = cx.update(|window, cx| {
            editor.read_with(cx, |editor, cx| {
                editor.focused_completion_editor(window, cx).is_some()
            })
        });
        assert!(!owner_focused, "焦点在别的输入框时不能认领补全键");
        assert_eq!(
            input.read_with(&*cx, |state, _| state.text().to_string()),
            "pri",
            "失焦只应收起菜单，不能写入候选"
        );
        drop(other);

        cx.update(|window, cx| {
            input.update(cx, |state, cx| {
                state.focus_handle.clone().focus(window, cx);
            });
        });
        let owner_focused = cx.update(|window, cx| {
            editor.read_with(cx, |editor, cx| {
                editor.focused_completion_editor(window, cx).is_some()
            })
        });
        assert!(owner_focused, "焦点回到编辑区后应重新认领补全键");
    }

    /// 回归：补全菜单不可见时，无条件的 CompletionConfirm 绑定必须让位，
    /// Enter 仍然只插入一个换行（不能吞掉普通编辑键）。
    #[gpui::test]
    fn enter_without_completion_menu_still_inserts_newline(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, false);
        cx.simulate_keystrokes("enter");

        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "pri\n",
            "菜单不可见时 Enter 必须回到普通换行语义"
        );
    }

    /// 回归：补全菜单可见时按 Tab 也只确认补全，不能同时插入缩进。
    #[gpui::test]
    fn tab_confirming_completion_does_not_indent(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, true);
        cx.simulate_keystrokes("tab");

        assert_eq!(
            input.read_with(cx, |state, _| state.text().to_string()),
            "println",
            "Tab 只能确认补全，不能再插入缩进"
        );
    }

    /// 回归：补全菜单不可见时，Tab 仍然执行普通缩进。
    #[gpui::test]
    fn tab_without_completion_menu_still_indents(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, false);
        cx.simulate_keystrokes("tab");

        let text = input.read_with(cx, |state, _| state.text().to_string());
        assert!(
            text.starts_with("pri") && text.len() > 3 && !text.contains('\n'),
            "菜单不可见时 Tab 必须回到普通缩进语义，实际 {text:?}"
        );
    }

    /// 回归：Enter 没被 `CompletionConfirm` 键位接住时，必须走
    /// `InputState::enter` 的兜底，交给 Editor 下一帧确认补全，而不是换行。
    ///
    /// 真实环境中键位上下文可能晚一帧（失焦/重渲染/用户覆盖键位），这条
    /// 路径保证「菜单可见时按 Enter」永远不会退化成换行。
    #[gpui::test]
    fn enter_action_falls_back_to_completion_instead_of_newline(cx: &mut gpui::TestAppContext) {
        let (_editor, input, cx) = completion_key_fixture(cx, true);
        // 绕过键位派发，直接走 `editor::Enter` 的 handler —— 模拟
        // `CompletionConfirm` 没有被派发的情况。
        cx.update(|window, cx| {
            input.update(cx, |state, cx| {
                state.enter(
                    &crate::components::input::Enter { secondary: false },
                    window,
                    cx,
                );
            });
        });
        assert!(
            !input
                .read_with(&*cx, |state, _| state.text().to_string())
                .contains('\n'),
            "兜底路径本身不能插入换行"
        );

        // 下一帧由 Editor 取走 accept 请求并执行确认。
        let _ = cx.refresh();
        assert_eq!(
            input.read_with(&*cx, |state, _| state.text().to_string()),
            "println",
            "Editor 必须把 Enter 兜底请求转成补全确认"
        );
    }
}

#[cfg(test)]
mod lsp_signature_tests {
    use super::signature_trigger_for;
    use ropey::Rope;

    #[test]
    fn open_paren_puts_cursor_in_params() {
        let t = Rope::from("foo(1, 2");
        assert!(
            signature_trigger_for(&t, t.len()),
            "cursor inside `(` should trigger"
        );
    }

    #[test]
    fn closed_paren_does_not_trigger() {
        let t = Rope::from("foo(1, 2)");
        // 光标在 `)` 之后：不在参数列表内。
        assert!(!signature_trigger_for(&t, t.len()));
    }

    #[test]
    fn no_paren_never_triggers() {
        let t = Rope::from("let x = 1;");
        assert!(!signature_trigger_for(&t, t.len()));
    }

    #[test]
    fn nested_paren_still_triggers() {
        let t = Rope::from("outer(inner(1");
        assert!(signature_trigger_for(&t, t.len()));
    }

    /// 回归：多字节字符（中文注释）不能让回溯 panic。
    ///
    /// 曾经按字节回退 `offset - 1` 并调 `Rope::char`，落在多字节字符
    /// 内部会直接 panic——本项目的中文注释里必现，表现为打开 .rs 文件
    /// 立刻崩溃。
    #[test]
    fn multibyte_text_does_not_panic() {
        let src = "fn main() { // 中文注释\n    foo(1\n";
        let t = Rope::from(src);
        // 光标在末尾（参数列表内），前面全是 CJK 字节。
        assert!(signature_trigger_for(&t, t.len()));
    }

    #[test]
    fn multibyte_without_paren_does_not_panic() {
        let t = Rope::from("// 中文注释 emoji 🎉 结尾");
        assert!(!signature_trigger_for(&t, t.len()));
    }

    #[test]
    fn cursor_at_zero_or_past_end_is_safe() {
        let t = Rope::from("abc");
        assert!(!signature_trigger_for(&t, 0));
        // 越界光标：内部会钳制到文本长度。
        assert!(!signature_trigger_for(&t, 999));
    }

    /// 光标恰好落在多字节字符**中间**也不能 panic（上游偏移算错时的情形）。
    #[test]
    fn cursor_inside_multibyte_char_is_safe() {
        let t = Rope::from("中文abc");
        assert!(!signature_trigger_for(&t, 1));
        assert!(!signature_trigger_for(&t, 2));
    }

    /// 回归：`Rope::char` 收的是**字节下标**，把 char 下标直接喂进去会在
    /// 中文/emoji 内部 panic。签名帮助每次请求都会取「光标前一个字符」。
    #[test]
    fn char_before_handles_multibyte_text() {
        use super::char_before;

        let t = Rope::from("中文abc");
        assert_eq!(char_before(&t, 0), None);
        assert_eq!(char_before(&t, 3), Some('中'));
        assert_eq!(char_before(&t, 6), Some('文'));
        assert_eq!(char_before(&t, 7), Some('a'));
        // 落在多字节字符内部：向左吸附后取前一个字符（1 → 0，无前字符）。
        assert_eq!(char_before(&t, 1), None);
        assert_eq!(char_before(&t, 4), Some('中'));
        // 越界钳制到末尾。
        assert_eq!(char_before(&t, 999), Some('c'));

        let e = Rope::from("a🎉");
        assert_eq!(char_before(&e, e.len()), Some('🎉'));
        assert_eq!(char_before(&e, 3), Some('a'));
    }
}

#[cfg(test)]
mod md_tab_close_tests {
    use super::*;

    struct Host {
        editor: gpui::Entity<Editor>,
    }
    impl gpui::Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.editor.clone())
        }
    }

    #[gpui::test]
    fn sole_md_tab_close_button_closes_tab(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
        });
        cx.update(|cx| crate::editor::lsp::LspManager::init(cx));
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |editor, _| editor.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        let long: String = (0..40).map(|i| format!("line {i}\n\n")).collect();
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.open_file_with_content(
                    OpenFileRequest {
                        tab_id: "editor-notes.md#live".into(),
                        path_str: "notes.md".into(),
                        content: long.clone(),
                        path: std::path::PathBuf::from("notes.md"),
                        ssh_config: None,
                        encoding: FileEncoding::Utf8,
                        read_only: false,
                        is_loading: false,
                        live_mode: true,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        // 滚动长文档：滚出视口上方的行仍有窗口级鼠标监听，标签栏 x 不能被
        // 它们截走；同时测试轻微指针抖动下仍能关闭。
        let live = editor.read_with(cx, |e, _| e.open_files[0].live().unwrap().clone());
        cx.update(|window, cx| {
            window.focus(&live.read(cx).focus_handle(), cx);
            live.update(cx, |v, cx| v.scroll_by_y(-70.0, cx));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let tab = cx
            .debug_bounds("editor-notes.md#live")
            .expect("md tab bounds");
        let close_at = gpui::point(
            tab.origin.x + tab.size.width - px(17.0),
            tab.origin.y + tab.size.height / 2.0,
        );
        cx.simulate_mouse_down(close_at, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            gpui::point(close_at.x + px(4.0), close_at.y + px(1.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            gpui::point(close_at.x + px(4.0), close_at.y + px(1.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let open_files = editor.read_with(cx, |e, _| e.open_files.len());
        assert_eq!(
            open_files, 0,
            "sole md tab close button click after scrolling with pointer jitter must close the tab"
        );
    }

    #[gpui::test]
    fn sole_md_tab_opened_from_disk_closes_with_x(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
            crate::editor::lsp::LspManager::init(cx);
        });
        let dir = std::env::temp_dir().join(format!("dt-md-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("note.md");
        std::fs::write(&doc, "# hello\n\nworld\n").unwrap();
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| e.open_file(doc.clone(), window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let id = Box::leak(format!("editor-{}#live", doc.display()).into_boxed_str());
        let tab = cx.debug_bounds(id).expect("md tab bounds");
        let close_at = gpui::point(
            tab.origin.x + tab.size.width - px(17.0),
            tab.origin.y + tab.size.height / 2.0,
        );
        cx.simulate_click(close_at, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let n = editor.read_with(cx, |e, _| e.open_files.len());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(n, 0, "sole md tab opened from disk should close via x");
    }

    /// 完整 Editor 路径：在编辑器标签栏上把第一个文件标签水平拖到最后一个
    /// 标签右侧，open_files 顺序必须随之改变，且全程不进入 GPUI active_drag。
    #[gpui::test]
    fn editor_tab_drag_reorders_open_files(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::theme::init(cx);
            crate::settings::FontState::init(cx);
            crate::file_manager::watcher::init(cx);
            crate::editor::vim::init(cx);
            crate::keymap::init(cx);
            crate::editor::lsp::LspManager::init(cx);
        });
        let dir = std::env::temp_dir().join(format!("dt-tab-drag-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<_> = ["a.rs", "b.rs", "c.rs"]
            .iter()
            .map(|name| dir.join(name))
            .collect();
        for path in &paths {
            std::fs::write(path, "fn main() {}\n").unwrap();
        }
        let (host, cx) = cx.add_window_view(|window, cx| {
            let editor = cx.new(|cx| Editor::new(window, cx));
            editor.update(cx, |e, _| e.suppress_open_animation = true);
            Host { editor }
        });
        let editor = host.read_with(cx, |h, _| h.editor.clone());
        with_lsp_disabled(|| {
            cx.update(|window, cx| {
                editor.update(cx, |e, cx| {
                    for path in &paths {
                        e.open_file_with_content(
                            OpenFileRequest {
                                tab_id: Editor::local_tab_id(path),
                                path_str: path.to_string_lossy().to_string(),
                                content: "fn main() {}\n".into(),
                                path: path.clone(),
                                ssh_config: None,
                                encoding: FileEncoding::Utf8,
                                read_only: false,
                                is_loading: false,
                                live_mode: false,
                            },
                            window,
                            cx,
                        );
                    }
                });
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let ids: Vec<String> = paths
            .iter()
            .map(|p| Editor::local_tab_id(p).to_string())
            .collect();
        let bounds: Vec<_> = ids
            .iter()
            .map(|id| {
                let selector: &'static str = Box::leak(id.clone().into_boxed_str());
                cx.debug_bounds(selector).expect("tab bounds")
            })
            .collect();
        let first = bounds[0].center();
        let last = bounds[2];
        let target = gpui::point(last.right() + px(12.0), last.center().y);

        cx.simulate_mouse_move(first, None, gpui::Modifiers::none());
        cx.simulate_mouse_down(first, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            gpui::point(target.x, first.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert!(
            !cx.update(|_window, cx| cx.has_active_drag()),
            "编辑器标签拖拽不得进入 GPUI active_drag"
        );
        cx.simulate_mouse_up(target, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();

        let order: Vec<String> = editor.read_with(cx, |e, _| {
            e.open_files.iter().map(|f| f.id.to_string()).collect()
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            order,
            vec![ids[1].clone(), ids[2].clone(), ids[0].clone()],
            "水平拖拽后 open_files 顺序应改变"
        );
    }
}
