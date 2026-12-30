use super::*;
use crate::editor::git_status::{StatusCode, TrackedStatus};
use crate::file_manager::watcher::FsChangeKind;

fn event(path: &str) -> FsChangeEvent {
    FsChangeEvent::new(std::path::PathBuf::from(path), FsChangeKind::Modify)
}

#[test]
fn git_state_signal_paths_are_not_noise() {
    assert!(!is_git_noise_path(&event("/repo/.git/index")));
    assert!(!is_git_noise_path(&event("/repo/.git/HEAD")));
    assert!(!is_git_noise_path(&event("/repo/.git/refs/heads/main")));
    assert!(!is_git_noise_path(&event("/repo/.git/COMMIT_EDITMSG")));
    assert!(!is_git_noise_path(&event("/repo/.git/MERGE_HEAD")));
}

#[test]
fn git_high_frequency_paths_are_noise() {
    assert!(is_git_noise_path(&event("/repo/.git/objects/ab/cdef123")));
    assert!(is_git_noise_path(&event("/repo/.git/logs/HEAD")));
    assert!(is_git_noise_path(&event("/repo/.git/hooks/pre-commit")));
    assert!(is_git_noise_path(&event("/repo/.git/info/exclude")));
}

#[test]
fn git_lock_and_temp_files_are_noise() {
    assert!(is_git_noise_path(&event("/repo/.git/index.lock")));
    assert!(is_git_noise_path(&event("/repo/.git/refs/heads/main.lock")));
    assert!(is_git_noise_path(&event("/repo/.git/tmp_obj_123")));
}

#[test]
fn working_tree_and_non_git_paths_are_not_noise() {
    assert!(!is_git_noise_path(&event("/repo/src/main.rs")));
    assert!(!is_git_noise_path(&event("/other/project/file.txt")));
    assert!(!is_git_noise_path(&event("/repo/.git")));
    assert!(!is_git_noise_path(&event("/repo/github.md")));
}

#[gpui::test]
fn git_panel_defers_git_file_watches_until_repo_confirmed(cx: &mut gpui::TestAppContext) {
    cx.update(crate::file_manager::watcher::init);
    let panel = cx.new(GitPanel::new);
    let mut config = SshConnectionConfig::local();
    config.host = "127.0.0.1".to_string();
    config.port = 9;
    let fs: Arc<dyn FileSystem> = Arc::new(
        crate::file_manager::filesystem::RemoteFileSystem::new(config.clone()),
    );
    panel.update(cx, |p, cx| {
        p.set_workspace_path(
            std::path::PathBuf::from("/root/sn105_workspace/docs"),
            false,
            Some(config),
            Some(fs),
            cx,
        );
    });
    panel.update(cx, |p, _| {
        assert!(
            p.remote_git_watched.is_empty(),
            "确认仓库前不得 watch .git 文件，实际: {:?}",
            p.remote_git_watched
        );
        assert_eq!(
            p.workspace_path.as_deref(),
            Some(std::path::Path::new("/root/sn105_workspace/docs"))
        );
    });
}

#[test]
fn untracked_files_stage_not_unstage() {
    let entry = GitFileEntry {
        path: "new.txt".to_string(),
        status: FileStatus::Untracked,
        section: Section::Changes,
    };
    assert!(entry.can_stage());
    assert!(!entry.can_unstage());
    assert!(entry.should_stage());
    assert_eq!(entry.badge_letter(), 'U');
    assert_eq!(entry.file_name(), "new.txt");
    assert_eq!(entry.parent_dir(), None);
}

#[test]
fn staged_file_unstages_not_stages() {
    let entry = GitFileEntry {
        path: "a.rs".to_string(),
        status: FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Modified,
            worktree_status: StatusCode::Unmodified,
        }),
        section: Section::Staged,
    };
    assert_eq!(entry.status.staging(), StageStatus::Staged);
    assert!(!entry.can_stage());
    assert!(entry.can_unstage());
    assert!(!entry.should_stage());
}

#[test]
fn file_name_and_dir_split() {
    let entry = GitFileEntry {
        path: "src/main.rs".to_string(),
        status: FileStatus::Untracked,
        section: Section::Changes,
    };
    assert_eq!(entry.file_name(), "main.rs");
    assert_eq!(entry.parent_dir(), Some("src"));
}

#[test]
fn partially_staged_splits_into_both_sections_with_section_badges() {
    let status = FileStatus::Tracked(TrackedStatus {
        index_status: StatusCode::Added,
        worktree_status: StatusCode::Modified,
    });
    let raw = vec![StatusEntry {
        path: "src/lib.rs".to_string(),
        orig_path: None,
        status,
        section: Section::Changes,
    }];
    let expanded = expand_status_entries(&raw);
    assert_eq!(expanded.len(), 2);
    assert_eq!(expanded[0].section, Section::Staged);
    assert_eq!(expanded[0].badge_letter(), 'A');
    assert!(expanded[0].can_unstage());
    assert!(!expanded[0].can_stage());
    assert!(!expanded[0].can_discard());

    assert_eq!(expanded[1].section, Section::Changes);
    assert_eq!(expanded[1].badge_letter(), 'M');
    assert!(expanded[1].can_stage());
    assert!(!expanded[1].can_unstage());
    assert!(expanded[1].can_discard());
}

#[test]
fn tree_view_compacts_single_child_dirs_and_respects_collapse() {
    let files = vec![
        GitFileEntry {
            path: "src/sidebar_view/git_panel.rs".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        },
        GitFileEntry {
            path: "src/sidebar_view/file_tree.rs".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        },
        GitFileEntry {
            path: "Cargo.toml".to_string(),
            status: FileStatus::Untracked,
            section: Section::Changes,
        },
    ];

    let mut collapsed = HashSet::new();
    let entries = build_section_entries(Section::Changes, &files, true, &collapsed);
    // 期望：压缩目录 `src/sidebar_view` (depth 0) → 2 个文件 (depth 1) → 根目录 `Cargo.toml` (depth 0)
    assert_eq!(entries.len(), 4);
    match &entries[0] {
        GitListEntry::Dir(d) => {
            assert_eq!(d.path, "src/sidebar_view");
            assert_eq!(d.label, "src/sidebar_view");
            assert_eq!(d.depth, 0);
            assert_eq!(d.file_count, 2);
        }
        other => panic!("expected compacted Dir, got {other:?}"),
    }
    match &entries[1] {
        GitListEntry::File { entry, depth } => {
            assert_eq!(entry.file_name(), "file_tree.rs");
            assert_eq!(*depth, 1);
        }
        other => panic!("expected File, got {other:?}"),
    }
    match &entries[3] {
        GitListEntry::File { entry, depth } => {
            assert_eq!(entry.file_name(), "Cargo.toml");
            assert_eq!(*depth, 0);
        }
        other => panic!("expected root File, got {other:?}"),
    }

    // 折叠 `src/sidebar_view` 后只剩目录行和根文件
    collapsed.insert((Section::Changes, "src/sidebar_view".to_string()));
    let collapsed_entries = build_section_entries(Section::Changes, &files, true, &collapsed);
    assert_eq!(collapsed_entries.len(), 2);
}

#[test]
fn flat_view_emits_depth_zero_files_without_dirs() {
    let files = vec![GitFileEntry {
        path: "src/sidebar_view/git_panel.rs".to_string(),
        status: FileStatus::Untracked,
        section: Section::Changes,
    }];
    let entries = build_section_entries(Section::Changes, &files, false, &HashSet::new());
    assert_eq!(entries.len(), 1);
    match &entries[0] {
        GitListEntry::File { entry, depth } => {
            assert_eq!(entry.path, "src/sidebar_view/git_panel.rs");
            assert_eq!(*depth, 0);
        }
        other => panic!("expected File, got {other:?}"),
    }
}

#[test]
fn resolve_untracked_path_uses_active_nested_repo_root() {
    let repo = GitRepository::at_root("/workspace/packages/subrepo".to_string(), None);
    let full = resolve_untracked_full_path(&repo, "src/new_file.rs");
    assert_eq!(
        full,
        std::path::PathBuf::from("/workspace/packages/subrepo/src/new_file.rs")
    );
}

struct WrapProbeHost {
    input: Entity<InputState>,
}

impl Render for WrapProbeHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        use crate::components::input::EditorInput;
        div().w(px(300.)).child(
            div()
                .w_full()
                .min_h(px(64.0))
                .max_h(px(160.0))
                .overflow_hidden()
                .child(EditorInput::new(&self.input)),
        )
    }
}

#[gpui::test]
fn commit_style_input_soft_wraps(cx: &mut gpui::TestAppContext) {
    use crate::components::input::InputState;

    cx.update(crate::theme::init);
    let long =
        "这是一段很长的提交信息应该在到达盒子右缘时自动折行而不是横向滚出视野 ".repeat(6);
    let window = cx.open_window(gpui::size(px(400.), px(200.)), |window, cx| {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(3, 6)
                .placeholder("消息")
        });
        input.update(cx, |state, cx| state.set_text(long.clone(), cx));
        WrapProbeHost { input }
    });
    let handle: gpui::AnyWindowHandle = window.into();
    let cx = &mut gpui::VisualTestContext::from_window(handle, cx);
    cx.run_until_parked();

    let wrap_rows = cx.cx.update(|cx| {
        window
            .read_with(cx, |host, cx| {
                host.input.read(cx).display_map.wrap_row_count()
            })
            .unwrap_or(0)
    });
    assert!(
        wrap_rows > 1,
        "单行长文本在 300px 盒子里必须折成多行，实际 wrap 行数={wrap_rows}"
    );

    let handle = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).focus_handle.clone()
            })
            .unwrap()
    });
    cx.update(|w, cx| {
        w.focus(&handle, cx);
    });
    cx.run_until_parked();
    cx.simulate_input("第一行提交信息 ");
    cx.simulate_input(&"很长的补充说明 ".repeat(10));
    cx.run_until_parked();
    let (typed_text, typed_wraps) = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                let state = host.input.read(cx);
                (
                    state.value().to_string(),
                    state.display_map.wrap_row_count(),
                )
            })
            .unwrap_or_default()
    });
    assert!(
        typed_text.contains("补充说明"),
        "打字必须进入输入框，实际={typed_text:?}"
    );
    assert!(
        typed_wraps > 1,
        "打字输入的长文本必须折行，实际 wrap 行数={typed_wraps}"
    );

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let after_enter = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).value().to_string()
            })
            .unwrap_or_default()
    });
    assert!(
        after_enter.contains('\n'),
        "回车必须插入换行，实际={after_enter:?}"
    );

    let input = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, _| host.input.clone())
            .unwrap()
    });
    input.update(cx, |state, cx| {
        state.set_text("提交信息没有换行需要检查修复验证回归测试覆盖".repeat(8), cx);
    });
    cx.run_until_parked();
    let cjk_wraps = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).display_map.wrap_row_count()
            })
            .unwrap_or(0)
    });
    assert!(
        cjk_wraps > 1,
        "纯中文无空格长行必须折行，实际 wrap 行数={cjk_wraps}"
    );

    input.update(cx, |state, cx| {
        state.set_text("x".repeat(300), cx);
    });
    cx.run_until_parked();
    let ascii_wraps = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).display_map.wrap_row_count()
            })
            .unwrap_or(0)
    });
    assert!(
        ascii_wraps > 1,
        "无断点 ASCII 长串必须折行，实际 wrap 行数={ascii_wraps}"
    );

    input.update(cx, |state, cx| {
        state.set_text("l1\nl2\nl3\nl4\nl5", cx);
    });
    cx.run_until_parked();
    let grown_rows = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).mode.rows()
            })
            .unwrap_or(0)
    });
    assert_eq!(grown_rows, 5, "5 行内容盒子应长到 5 行，实际={grown_rows}");

    input.update(cx, |state, cx| {
        state.set_text("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8", cx);
    });
    cx.run_until_parked();
    let capped_rows = cx.cx.update(|cx| {
        window
            .read_with(cx, |host: &WrapProbeHost, cx| {
                host.input.read(cx).mode.rows()
            })
            .unwrap_or(0)
    });
    assert_eq!(capped_rows, 6, "8 行内容应钳制在 6 行，实际={capped_rows}");
}
