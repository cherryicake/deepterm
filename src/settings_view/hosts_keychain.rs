//! 设置窗口内的「远程主机」与「钥匙串」页面（macOS System Settings 风格）。
//!
//! 承载原侧边栏「已保存 → Host / Keychain」的全部功能：
//! - 远程主机：搜索、新建/编辑/删除主机、新建/重命名/删除文件夹、排序、直连/系统代理连接、复制地址
//! - 钥匙串：搜索、密钥与身份分组展示、新建/编辑/删除条目

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, ClipboardItem, Context, MouseButton, SharedString, Window, div, px};

use crate::assets::Icon;
use crate::components::input::EditorInput;
use crate::components::modal::Modal;
use crate::settings_view::folder_dialog::{FolderDialogMode, FolderNameDialog};
use crate::settings_view::host_form::NewHostForm;
use crate::settings_view::hosts_view::{Host, folder_subtitle, load_grouped_hosts_from, sort_hosts};
use crate::settings_view::keychain_editor::KeychainEditor;
use crate::ssh::config::{
    HostGroup, SortMode, SshConnectionConfig, SshGlobalConfig, sort_host_groups,
};
use crate::ssh::keychain::{KeychainItem, KeychainItemKind, KeychainStore};
use crate::theme::{ActiveTheme, UiTheme};
use crate::workspace::window_manager::WindowManager;

use super::controls::{
    card_background, macos_segmented, settings_card, settings_section, tinted_label_color,
};
use super::{SettingsModalKind, SettingsWindow};

impl SettingsWindow {
    // ============================== 弹窗管理 ==============================

    pub(super) fn close_modal(&mut self, cx: &mut gpui::App) {
        self.modal_state.update(cx, |modal, cx| modal.close(cx));
        self.active_modal = SettingsModalKind::None;
    }

    pub(super) fn build_active_modal(&mut self, cx: &mut Context<Self>) -> Option<Modal> {
        let modal_state = self.modal_state.read(cx);
        if !modal_state.is_rendered() {
            return None;
        }
        let entity = cx.entity();
        let (modal_id, child, width, max_height) = match self.active_modal {
            SettingsModalKind::Host => {
                let form = self.host_form.as_ref()?.clone();
                (
                    "settings-host-modal",
                    form.into_any_element(),
                    px(540.0),
                    px(600.0),
                )
            }
            SettingsModalKind::Folder => {
                let dlg = self.folder_dialog.as_ref()?.clone();
                (
                    "settings-folder-modal",
                    dlg.into_any_element(),
                    px(380.0),
                    px(360.0),
                )
            }
            SettingsModalKind::Keychain => {
                let editor = self.keychain_editor.as_ref()?.clone();
                (
                    "settings-keychain-modal",
                    editor.into_any_element(),
                    px(500.0),
                    px(560.0),
                )
            }
            SettingsModalKind::None => return None,
        };

        Some(
            Modal::new(modal_id)
                .width(width)
                .max_height(max_height)
                .padding(px(0.0))
                .rounded(px(20.0))
                .closing(modal_state.is_closing())
                .epoch(modal_state.epoch())
                .on_close(move |_window, cx| {
                    entity.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                })
                .child(child),
        )
    }

    fn open_new_host_modal(
        &mut self,
        target_group: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = self
            .host_form
            .get_or_insert_with(|| NewHostForm::new(window, cx))
            .clone();
        let view = cx.entity().clone();
        form.update(cx, |form, cx| {
            form.reset(cx);
            if let Some(gid) = target_group {
                form.set_target_group(Some(gid), cx);
            }
            let close = {
                let view = view.clone();
                move |cx: &mut gpui::App| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            };
            form.on_cancel({
                let close = close.clone();
                move |cx| close(cx)
            });
            form.on_saved(move |cx| close(cx));
        });
        self.active_modal = SettingsModalKind::Host;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn open_edit_host_modal(
        &mut self,
        config: &SshConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = self
            .host_form
            .get_or_insert_with(|| NewHostForm::new(window, cx))
            .clone();
        let view = cx.entity().clone();
        form.update(cx, |form, cx| {
            form.edit_config(config, cx);
            let close = {
                let view = view.clone();
                move |cx: &mut gpui::App| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            };
            form.on_cancel({
                let close = close.clone();
                move |cx| close(cx)
            });
            form.on_saved({
                let close = close.clone();
                move |cx| close(cx)
            });
            form.on_deleted(move |cx| close(cx));
        });
        self.active_modal = SettingsModalKind::Host;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn open_create_folder_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = FolderNameDialog::new(window, cx, FolderDialogMode::Create);
        let view = cx.entity().clone();
        let dialog_weak = dialog.downgrade();
        dialog.update(cx, |dialog, _| {
            dialog.on_cancel({
                let view = view.clone();
                move |cx| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            });
            dialog.on_confirm({
                let view = view.clone();
                move |name, cx| {
                    let mut cfg = SshGlobalConfig::load();
                    match cfg.create_group(&name) {
                        Ok(_) => {
                            let _ = cfg.save();
                            view.update(cx, |this, cx| {
                                this.close_modal(cx);
                                cx.notify();
                            });
                        }
                        Err(err) => {
                            if let Some(d) = dialog_weak.upgrade() {
                                d.update(cx, |dlg, cx| dlg.set_error(err, cx));
                            }
                        }
                    }
                }
            });
        });
        self.folder_dialog = Some(dialog);
        self.active_modal = SettingsModalKind::Folder;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn open_rename_folder_modal(
        &mut self,
        folder_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = SshGlobalConfig::load().find_group(&folder_id).cloned() else {
            return;
        };
        let dialog = FolderNameDialog::new(
            window,
            cx,
            FolderDialogMode::Rename {
                old_name: group.name.clone(),
            },
        );
        let view = cx.entity().clone();
        let dialog_weak = dialog.downgrade();
        dialog.update(cx, |dialog, _| {
            dialog.on_cancel({
                let view = view.clone();
                move |cx| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            });
            let fid = folder_id.clone();
            dialog.on_confirm({
                let view = view.clone();
                move |new_name, cx| {
                    let mut cfg = SshGlobalConfig::load();
                    match cfg.rename_group(&fid, &new_name) {
                        Ok(_) => {
                            let _ = cfg.save();
                            view.update(cx, |this, cx| {
                                this.close_modal(cx);
                                cx.notify();
                            });
                        }
                        Err(err) => {
                            if let Some(d) = dialog_weak.upgrade() {
                                d.update(cx, |dlg, cx| dlg.set_error(err, cx));
                            }
                        }
                    }
                }
            });
        });
        self.folder_dialog = Some(dialog);
        self.active_modal = SettingsModalKind::Folder;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn confirm_delete_folder(
        &mut self,
        folder_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "删除文件夹",
            Some("确定删除文件夹？\n\n选择「仅删除文件夹」会将其中主机移至未分组，选择「删除文件夹及主机」会一并删除。"),
            &["仅删除文件夹", "删除文件夹及主机", "取消"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if let Ok(choice) = prompt.await {
                if choice == 2 {
                    return;
                }
                let delete_hosts = choice == 1;
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        let mut cfg = SshGlobalConfig::load();
                        let _ = cfg.delete_group(&folder_id, delete_hosts);
                        let _ = cfg.save();
                        if this.host_current_folder.as_deref() == Some(folder_id.as_str()) {
                            this.host_current_folder = None;
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn confirm_delete_host(
        &mut self,
        host_id: String,
        host_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        let message = format!("确定要删除主机「{}」吗？此操作不可撤销。", host_name);
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "确认删除主机",
            Some(&message),
            &["删除", "取消"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if let Ok(0) = prompt.await
                && let Some(entity) = weak.upgrade()
            {
                entity.update(cx, |_this, cx| {
                    if let Ok(mut global) = SshGlobalConfig::load_or_create() {
                        global.remove_connection(&host_id);
                        let _ = global.save();
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_new_keychain_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self
            .keychain_editor
            .get_or_insert_with(|| KeychainEditor::new(window, cx))
            .clone();
        let view = cx.entity().clone();
        editor.update(cx, |ed, cx| {
            ed.start_new_key(cx);
            let close = {
                let view = view.clone();
                move |cx: &mut gpui::App| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            };
            ed.on_cancel({
                let close = close.clone();
                move |cx| close(cx)
            });
            ed.on_saved(move |cx| close(cx));
        });
        self.active_modal = SettingsModalKind::Keychain;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn open_edit_keychain_modal(
        &mut self,
        item: &KeychainItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self
            .keychain_editor
            .get_or_insert_with(|| KeychainEditor::new(window, cx))
            .clone();
        let view = cx.entity().clone();
        editor.update(cx, |ed, cx| {
            ed.load_item(item, cx);
            let close = {
                let view = view.clone();
                move |cx: &mut gpui::App| {
                    view.update(cx, |this, cx| {
                        this.close_modal(cx);
                        cx.notify();
                    });
                }
            };
            ed.on_cancel({
                let close = close.clone();
                move |cx| close(cx)
            });
            ed.on_saved({
                let close = close.clone();
                move |cx| close(cx)
            });
            ed.on_deleted(move |cx| close(cx));
        });
        self.active_modal = SettingsModalKind::Keychain;
        self.modal_state.update(cx, |modal, cx| modal.open(cx));
        cx.notify();
    }

    fn confirm_delete_keychain_item(
        &mut self,
        item_id: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        let message = format!("确定要删除「{}」吗？此操作不可撤销。", label);
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "确认删除钥匙串项目",
            Some(&message),
            &["删除", "取消"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if let Ok(0) = prompt.await
                && let Some(entity) = weak.upgrade()
            {
                entity.update(cx, |_this, cx| {
                    let mut store = KeychainStore::load_or_default();
                    let _ = store.delete_item(&item_id);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ============================== 远程主机页 ==============================

    pub(super) fn render_remote_hosts_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();

        let config = SshGlobalConfig::load_shared();
        let keychain = KeychainStore::load_shared_or_default();
        let (hosts, configs, mut groups) = load_grouped_hosts_from(&config, &keychain);

        let mut host_counts: HashMap<String, usize> = HashMap::new();
        for host in &hosts {
            if let Some(gid) = host.group_id.as_ref() {
                *host_counts.entry(gid.to_string()).or_insert(0) += 1;
            }
        }
        sort_host_groups(&mut groups, config.folder_sort, Some(&host_counts));

        // 若当前文件夹已被删除，自动退回根目录
        if let Some(ref fid) = self.host_current_folder
            && !groups.iter().any(|g| g.id == fid.as_ref())
        {
            self.host_current_folder = None;
        }

        let current_folder = self.host_current_folder.clone();
        let query = self.host_search_query.trim().to_lowercase();

        // 顶部工具栏：搜索胶囊 + 新建主机 + 新建文件夹
        let search_focused = self
            .host_search_input
            .read(cx)
            .focus_handle
            .is_focused(window);
        let has_query = !self.host_search_query.is_empty();

        let search_bar = div()
            .flex_1()
            .min_w_0()
            .h(px(28.0))
            .px(px(11.0))
            .rounded_full()
            .bg(if is_dark {
                theme.text.opacity(0.07)
            } else {
                gpui::black().opacity(0.055)
            })
            .border_1()
            .border_color(if search_focused {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                gpui::svg()
                    .size(px(12.5))
                    .path(Icon::MagnifyingGlass.path())
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(EditorInput::new(&self.host_search_input).small().transparent()),
            )
            .when(has_query, |this| {
                this.child(
                    div()
                        .id("clear-host-search")
                        .size(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.host_search_query.clear();
                            this.host_search_input.update(cx, |input, cx| {
                                input.set_text(String::new(), cx);
                            });
                            cx.notify();
                        }))
                        .child(
                            gpui::svg()
                                .size(px(13.0))
                                .path(Icon::XmarkCircleFill.path())
                                .text_color(theme.text_muted),
                        ),
                )
            });

        let target_group_for_new = current_folder.clone().map(|s| s.to_string());
        let new_host_btn = primary_pill_button(
            "settings-new-host-btn",
            "新建主机",
            Some(Icon::Plus),
            theme,
            cx.listener(move |this, _, window, cx| {
                this.open_new_host_modal(target_group_for_new.clone(), window, cx);
            }),
        );

        let new_folder_btn = secondary_pill_button(
            "settings-new-folder-btn",
            "新建文件夹",
            Some(Icon::Folder),
            theme,
            is_dark,
            cx.listener(|this, _, window, cx| {
                this.open_create_folder_modal(window, cx);
            }),
        );

        let toolbar = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(search_bar)
            .when(current_folder.is_none(), |this| this.child(new_folder_btn))
            .child(new_host_btn);

        // 排序控制条（复用 macos_segmented）
        let active_sort = match config.host_sort {
            SortMode::NameAsc => "name_asc",
            SortMode::NameDesc => "name_desc",
            SortMode::CreatedDesc => "created_desc",
            SortMode::CreatedAsc => "created_asc",
            SortMode::CountDesc | SortMode::Custom => "name_asc",
        };
        let sort_bar = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "共 {} 台主机 · {} 个文件夹（双击主机可直接连接）",
                        hosts.len(),
                        groups.len()
                    )),
            )
            .child(macos_segmented(
                "settings-host-sort",
                &[
                    ("name_asc", "A→Z"),
                    ("name_desc", "Z→A"),
                    ("created_desc", "最新"),
                    ("created_asc", "最早"),
                ],
                active_sort,
                theme,
                is_dark,
                |value, _, cx| {
                    let mode = match value {
                        "name_desc" => SortMode::NameDesc,
                        "created_desc" => SortMode::CreatedDesc,
                        "created_asc" => SortMode::CreatedAsc,
                        _ => SortMode::NameAsc,
                    };
                    let mut cfg = SshGlobalConfig::load();
                    cfg.folder_sort = mode;
                    cfg.host_sort = mode;
                    let _ = cfg.save();
                    cx.refresh_windows();
                },
            ));

        let mut page = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(toolbar)
            .child(sort_bar);

        if let Some(ref fid) = current_folder {
            // 文件夹详情页：面包屑卡片 + 文件夹内主机列表
            let folder_name = groups
                .iter()
                .find(|g| g.id == fid.as_ref())
                .map(|g| g.name.clone())
                .unwrap_or_else(|| "文件夹".to_string());
            let folder_id_str = fid.to_string();
            let folder_configs: Vec<SshConnectionConfig> = configs
                .iter()
                .filter(|c| c.group_id.as_deref() == Some(fid.as_ref()))
                .cloned()
                .collect();
            let folder_host_count = folder_configs.len();

            let breadcrumb_card = div()
                .w_full()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(12.0))
                .bg(card_background(theme, is_dark))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .min_w_0()
                        .child(secondary_pill_button(
                            "settings-folder-back",
                            "返回全部",
                            Some(Icon::ChevronLeft),
                            theme,
                            is_dark,
                            cx.listener(|this, _, _, cx| {
                                this.host_current_folder = None;
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(folder_name),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .child(folder_subtitle(folder_host_count)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .when(folder_host_count > 0, |this| {
                            let all_cfgs = folder_configs.clone();
                            this.child(subtle_action_button(
                                "settings-folder-connect-all",
                                "连接全部",
                                true,
                                theme,
                                is_dark,
                                move |_, _, cx| {
                                    for cfg in &all_cfgs {
                                        WindowManager::connect_ssh_host(cfg.clone(), cx);
                                    }
                                },
                            ))
                        })
                        .child(subtle_action_button(
                            "settings-folder-rename",
                            "重命名",
                            false,
                            theme,
                            is_dark,
                            cx.listener({
                                let fid = folder_id_str.clone();
                                move |this, _, window, cx| {
                                    this.open_rename_folder_modal(fid.clone(), window, cx);
                                }
                            }),
                        ))
                        .child(danger_icon_button(
                            "settings-folder-delete",
                            theme,
                            is_dark,
                            cx.listener({
                                let fid = folder_id_str.clone();
                                move |this, _, window, cx| {
                                    this.confirm_delete_folder(fid.clone(), window, cx);
                                }
                            }),
                        )),
                );

            page = page.child(breadcrumb_card);

            let mut folder_hosts: Vec<Host> = hosts
                .iter()
                .filter(|h| h.group_id.as_deref() == Some(fid.as_ref()))
                .filter(|h| host_matches_query(h, &query))
                .cloned()
                .collect();
            sort_hosts(&mut folder_hosts, config.host_sort);

            if folder_hosts.is_empty() {
                page = page.child(render_empty_card(
                    if query.is_empty() {
                        "此文件夹下暂无主机"
                    } else {
                        "没有匹配的主机"
                    },
                    if query.is_empty() {
                        "点击右上角「新建主机」即可添加到当前文件夹"
                    } else {
                        "尝试更换关键词或清空搜索框"
                    },
                    theme,
                    is_dark,
                ));
            } else {
                let rows: Vec<AnyElement> = folder_hosts
                    .iter()
                    .enumerate()
                    .map(|(idx, host)| {
                        self.render_host_card_row(idx, host, &configs, theme, is_dark, cx)
                    })
                    .collect();
                page = page.child(settings_section(
                    format!("文件夹内主机（{}）", folder_hosts.len()),
                    settings_card(rows, theme, is_dark),
                    theme,
                ));
            }
        } else {
            // 根目录：文件夹卡片 + 未分组主机卡片
            let visible_groups: Vec<&HostGroup> = groups
                .iter()
                .filter(|g| {
                    if query.is_empty() || g.name.to_lowercase().contains(&query) {
                        return true;
                    }
                    hosts.iter().any(|h| {
                        h.group_id.as_deref() == Some(g.id.as_str())
                            && host_matches_query(h, &query)
                    })
                })
                .collect();

            if !visible_groups.is_empty() {
                let folder_rows: Vec<AnyElement> = visible_groups
                    .iter()
                    .enumerate()
                    .map(|(idx, group)| {
                        let count = host_counts.get(&group.id).copied().unwrap_or(0);
                        self.render_folder_card_row(idx, group, count, &configs, theme, is_dark, cx)
                    })
                    .collect();
                page = page.child(settings_section(
                    format!("文件夹（{}）", visible_groups.len()),
                    settings_card(folder_rows, theme, is_dark),
                    theme,
                ));
            }

            let mut ungrouped: Vec<Host> = hosts
                .iter()
                .filter(|h| h.group_id.is_none())
                .filter(|h| host_matches_query(h, &query))
                .cloned()
                .collect();
            sort_hosts(&mut ungrouped, config.host_sort);

            if !ungrouped.is_empty() {
                let host_rows: Vec<AnyElement> = ungrouped
                    .iter()
                    .enumerate()
                    .map(|(idx, host)| {
                        self.render_host_card_row(idx, host, &configs, theme, is_dark, cx)
                    })
                    .collect();
                let section_title = if groups.is_empty() {
                    format!("远程主机（{}）", ungrouped.len())
                } else {
                    format!("未分组主机（{}）", ungrouped.len())
                };
                page = page.child(settings_section(
                    section_title,
                    settings_card(host_rows, theme, is_dark),
                    theme,
                ));
            } else if visible_groups.is_empty() {
                page = page.child(render_empty_card(
                    if query.is_empty() {
                        "暂无已保存的远程主机"
                    } else {
                        "未找到匹配的主机或文件夹"
                    },
                    if query.is_empty() {
                        "点击右上角「新建主机」保存 SSH 连接配置，随时一键直连"
                    } else {
                        "尝试更换搜索关键词或清空搜索框"
                    },
                    theme,
                    is_dark,
                ));
            }
        }

        page.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_folder_card_row(
        &self,
        idx: usize,
        group: &HostGroup,
        count: usize,
        configs: &[SshConnectionConfig],
        theme: UiTheme,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let folder_id = group.id.clone();
        let folder_id_shared: SharedString = folder_id.clone().into();
        let folder_configs: Vec<SshConnectionConfig> = configs
            .iter()
            .filter(|c| c.group_id.as_deref() == Some(folder_id.as_str()))
            .cloned()
            .collect();

        div()
            .id(("settings-folder-row", idx))
            .w_full()
            .min_h(px(46.0))
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(theme.text.opacity(0.035)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.host_current_folder = Some(folder_id_shared.clone());
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(28.0))
                            .rounded(px(7.5))
                            .bg(theme.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .child(
                                gpui::svg()
                                    .size(px(14.5))
                                    .path(Icon::Folder.path())
                                    .text_color(theme.accent_foreground),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(group.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child(folder_subtitle(count)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .when(count > 0, |this| {
                        let cfgs = folder_configs.clone();
                        this.child(subtle_action_button(
                            ("settings-folder-connect", idx),
                            "连接",
                            true,
                            theme,
                            is_dark,
                            move |_, _, cx| {
                                for cfg in &cfgs {
                                    WindowManager::connect_ssh_host(cfg.clone(), cx);
                                }
                            },
                        ))
                    })
                    .child(subtle_action_button(
                        ("settings-folder-rename-row", idx),
                        "重命名",
                        false,
                        theme,
                        is_dark,
                        cx.listener({
                            let fid = folder_id.clone();
                            move |this, _, window, cx| {
                                this.open_rename_folder_modal(fid.clone(), window, cx);
                            }
                        }),
                    ))
                    .child(danger_icon_button(
                        ("settings-folder-delete-row", idx),
                        theme,
                        is_dark,
                        cx.listener({
                            let fid = folder_id.clone();
                            move |this, _, window, cx| {
                                this.confirm_delete_folder(fid.clone(), window, cx);
                            }
                        }),
                    ))
                    .child(
                        gpui::svg()
                            .size(px(10.0))
                            .path(Icon::ChevronRight.path())
                            .text_color(theme.text_muted),
                    ),
            )
            .into_any_element()
    }

    fn render_host_card_row(
        &self,
        idx: usize,
        host: &Host,
        configs: &[SshConnectionConfig],
        theme: UiTheme,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let icon_color = host.icon_color.to_hsla(cx);
        let host_id = host.id.to_string();
        let host_name = host.name.to_string();
        let matched_config = configs.iter().find(|c| c.id() == host_id).cloned();

        let connect_cfg = matched_config.clone();
        let proxy_cfg = matched_config.clone();
        let edit_cfg = matched_config.clone();
        let dbl_cfg = matched_config.clone();
        let copy_addr = matched_config
            .as_ref()
            .map(|c| c.host.clone())
            .or_else(|| host.hostname.as_ref().map(|h| h.to_string()));

        div()
            .id(("settings-host-row", idx))
            .w_full()
            .min_h(px(48.0))
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(theme.text.opacity(0.035)))
            .on_click(move |event, _, cx| {
                if event.click_count() >= 2
                    && let Some(ref cfg) = dbl_cfg
                {
                    WindowManager::connect_ssh_host(cfg.clone(), cx);
                }
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(28.0))
                            .rounded(px(7.5))
                            .bg(icon_color)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .child(
                                gpui::svg()
                                    .size(px(14.5))
                                    .path(host.os_icon.unwrap_or(Icon::Server).path())
                                    .text_color(gpui::white()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .overflow_hidden()
                                    .child(host_name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .overflow_hidden()
                                    .child(host.subtitle()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .when_some(connect_cfg, |this, cfg| {
                        this.child(subtle_action_button(
                            ("settings-host-connect", idx),
                            "连接",
                            true,
                            theme,
                            is_dark,
                            move |_, _, cx| {
                                WindowManager::connect_ssh_host(cfg.clone(), cx);
                            },
                        ))
                    })
                    .when_some(proxy_cfg, |this, mut cfg| {
                        cfg.use_system_proxy = true;
                        this.child(subtle_action_button(
                            ("settings-host-proxy", idx),
                            "代理",
                            false,
                            theme,
                            is_dark,
                            move |_, _, cx| {
                                WindowManager::connect_ssh_host(cfg.clone(), cx);
                            },
                        ))
                    })
                    .when_some(copy_addr, |this, addr| {
                        this.child(subtle_action_button(
                            ("settings-host-copy", idx),
                            "复制",
                            false,
                            theme,
                            is_dark,
                            move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(addr.clone()));
                            },
                        ))
                    })
                    .when_some(edit_cfg, |this, cfg| {
                        this.child(subtle_action_button(
                            ("settings-host-edit", idx),
                            "编辑",
                            false,
                            theme,
                            is_dark,
                            cx.listener(move |this, _, window, cx| {
                                this.open_edit_host_modal(&cfg, window, cx);
                            }),
                        ))
                    })
                    .child(danger_icon_button(
                        ("settings-host-delete", idx),
                        theme,
                        is_dark,
                        cx.listener(move |this, _, window, cx| {
                            this.confirm_delete_host(
                                host_id.clone(),
                                host_name.clone(),
                                window,
                                cx,
                            );
                        }),
                    )),
            )
            .into_any_element()
    }

    // ============================== 钥匙串页 ==============================

    pub(super) fn render_keychain_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();

        let store = KeychainStore::load_shared_or_default();
        let query = self.keychain_search_query.trim().to_lowercase();

        let filtered: Vec<KeychainItem> = store
            .items
            .iter()
            .filter(|item| {
                query.is_empty()
                    || item.label.to_lowercase().contains(&query)
                    || item.subtitle().to_lowercase().contains(&query)
            })
            .cloned()
            .collect();

        let keys: Vec<KeychainItem> = filtered
            .iter()
            .filter(|item| item.kind == KeychainItemKind::Key)
            .cloned()
            .collect();
        let identities: Vec<KeychainItem> = filtered
            .iter()
            .filter(|item| item.kind == KeychainItemKind::Identity)
            .cloned()
            .collect();

        // 顶部工具栏：搜索框 + 新建按钮
        let search_focused = self
            .keychain_search_input
            .read(cx)
            .focus_handle
            .is_focused(window);
        let has_query = !self.keychain_search_query.is_empty();

        let search_bar = div()
            .flex_1()
            .min_w_0()
            .h(px(28.0))
            .px(px(11.0))
            .rounded_full()
            .bg(if is_dark {
                theme.text.opacity(0.07)
            } else {
                gpui::black().opacity(0.055)
            })
            .border_1()
            .border_color(if search_focused {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                gpui::svg()
                    .size(px(12.5))
                    .path(Icon::MagnifyingGlass.path())
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(EditorInput::new(&self.keychain_search_input).small().transparent()),
            )
            .when(has_query, |this| {
                this.child(
                    div()
                        .id("clear-keychain-search")
                        .size(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.keychain_search_query.clear();
                            this.keychain_search_input.update(cx, |input, cx| {
                                input.set_text(String::new(), cx);
                            });
                            cx.notify();
                        }))
                        .child(
                            gpui::svg()
                                .size(px(13.0))
                                .path(Icon::XmarkCircleFill.path())
                                .text_color(theme.text_muted),
                        ),
                )
            });

        let new_btn = primary_pill_button(
            "settings-new-keychain-btn",
            "新建密钥 / 身份",
            Some(Icon::Plus),
            theme,
            cx.listener(|this, _, window, cx| {
                this.open_new_keychain_modal(window, cx);
            }),
        );

        let toolbar = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(search_bar)
            .child(new_btn);

        let summary_text = div()
            .text_size(px(11.5))
            .text_color(theme.text_muted)
            .child(format!(
                "共 {} 个密钥 · {} 个身份（双击项目可编辑）",
                store
                    .items
                    .iter()
                    .filter(|i| i.kind == KeychainItemKind::Key)
                    .count(),
                store
                    .items
                    .iter()
                    .filter(|i| i.kind == KeychainItemKind::Identity)
                    .count(),
            ));

        let mut page = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(toolbar)
            .child(summary_text);

        if keys.is_empty() && identities.is_empty() {
            page = page.child(render_empty_card(
                if query.is_empty() {
                    "钥匙串中暂无项目"
                } else {
                    "未找到匹配的密钥或身份"
                },
                if query.is_empty() {
                    "点击右上角「新建密钥 / 身份」添加 SSH 私钥或登录凭据"
                } else {
                    "尝试更换搜索关键词或清空搜索框"
                },
                theme,
                is_dark,
            ));
            return page.into_any_element();
        }

        if !keys.is_empty() {
            let key_rows: Vec<AnyElement> = keys
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    self.render_keychain_card_row(
                        idx,
                        item,
                        Icon::KeyShield,
                        theme.warning,
                        theme,
                        is_dark,
                        cx,
                    )
                })
                .collect();
            page = page.child(settings_section(
                format!("密钥（{}）", keys.len()),
                settings_card(key_rows, theme, is_dark),
                theme,
            ));
        }

        if !identities.is_empty() {
            let identity_rows: Vec<AnyElement> = identities
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    self.render_keychain_card_row(
                        idx + keys.len(),
                        item,
                        Icon::PersonBadgeKey,
                        theme.success,
                        theme,
                        is_dark,
                        cx,
                    )
                })
                .collect();
            page = page.child(settings_section(
                format!("身份（{}）", identities.len()),
                settings_card(identity_rows, theme, is_dark),
                theme,
            ));
        }

        page.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_keychain_card_row(
        &self,
        idx: usize,
        item: &KeychainItem,
        icon: Icon,
        badge_bg: gpui::Hsla,
        theme: UiTheme,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item_for_edit = item.clone();
        let item_for_dbl = item.clone();
        let delete_id = item.id.clone();
        let delete_label = item.label.clone();

        div()
            .id(("settings-keychain-row", idx))
            .w_full()
            .min_h(px(48.0))
            .px(px(12.0))
            .py(px(7.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(move |s| s.bg(theme.text.opacity(0.035)))
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                if event.click_count() >= 2 {
                    this.open_edit_keychain_modal(&item_for_dbl, window, cx);
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(28.0))
                            .rounded(px(7.5))
                            .bg(badge_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_none()
                            .child(
                                gpui::svg()
                                    .size(px(14.5))
                                    .path(icon.path())
                                    .text_color(gpui::white()),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .overflow_hidden()
                                    .child(item.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .overflow_hidden()
                                    .child(item.subtitle()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(subtle_action_button(
                        ("settings-keychain-edit", idx),
                        "编辑",
                        false,
                        theme,
                        is_dark,
                        cx.listener(move |this, _, window, cx| {
                            this.open_edit_keychain_modal(&item_for_edit, window, cx);
                        }),
                    ))
                    .child(danger_icon_button(
                        ("settings-keychain-delete", idx),
                        theme,
                        is_dark,
                        cx.listener(move |this, _, window, cx| {
                            this.confirm_delete_keychain_item(
                                delete_id.clone(),
                                delete_label.clone(),
                                window,
                                cx,
                            );
                        }),
                    )),
            )
            .into_any_element()
    }
}

fn host_matches_query(host: &Host, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    host.name.to_lowercase().contains(query)
        || host
            .hostname
            .as_ref()
            .is_some_and(|h| h.to_lowercase().contains(query))
        || host
            .username
            .as_ref()
            .is_some_and(|u| u.to_lowercase().contains(query))
        || host
            .auth_label
            .as_ref()
            .is_some_and(|a| a.to_lowercase().contains(query))
}

fn primary_pill_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    icon: Option<Icon>,
    theme: UiTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let bg = theme.accent;
    let hover_bg = theme.accent_hover;
    let fg = theme.accent_foreground;
    div()
        .id(id)
        .h(px(26.0))
        .px(px(12.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .text_size(px(12.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .when_some(icon, |this, ic| {
            this.child(
                gpui::svg()
                    .size(px(12.0))
                    .path(ic.path())
                    .text_color(fg),
            )
        })
        .child(label)
        .into_any_element()
}

fn secondary_pill_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    icon: Option<Icon>,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .h(px(26.0))
        .px(px(11.0))
        .rounded_full()
        .bg(theme.text.opacity(if is_dark { 0.08 } else { 0.06 }))
        .hover(move |s| s.bg(theme.text.opacity(if is_dark { 0.13 } else { 0.10 })))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .text_size(px(12.0))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .when_some(icon, |this, ic| {
            this.child(
                gpui::svg()
                    .size(px(11.0))
                    .path(ic.path())
                    .text_color(theme.text_muted),
            )
        })
        .child(label)
        .into_any_element()
}

fn subtle_action_button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    accent: bool,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let bg = if accent {
        theme.accent.opacity(if is_dark { 0.20 } else { 0.12 })
    } else {
        theme.text.opacity(if is_dark { 0.075 } else { 0.055 })
    };
    let hover_bg = if accent {
        theme.accent.opacity(if is_dark { 0.30 } else { 0.20 })
    } else {
        theme.text.opacity(if is_dark { 0.13 } else { 0.10 })
    };
    let text_color = if accent {
        tinted_label_color(theme.accent, is_dark)
    } else {
        theme.text
    };

    div()
        .id(id)
        .h(px(23.0))
        .px(px(9.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(text_color)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label)
        .into_any_element()
}

fn danger_icon_button(
    id: impl Into<gpui::ElementId>,
    theme: UiTheme,
    is_dark: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let danger = theme.error;
    let icon_color = tinted_label_color(danger, is_dark);
    div()
        .id(id)
        .size(px(23.0))
        .rounded_full()
        .bg(theme.text.opacity(if is_dark { 0.075 } else { 0.055 }))
        .hover(move |s| s.bg(danger.opacity(if is_dark { 0.22 } else { 0.14 })))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(
            gpui::svg()
                .size(px(12.0))
                .path("icons/trash.svg")
                .text_color(icon_color),
        )
        .into_any_element()
}

fn render_empty_card(
    title: &'static str,
    subtitle: &'static str,
    theme: UiTheme,
    is_dark: bool,
) -> AnyElement {
    div()
        .w_full()
        .py(px(36.0))
        .px(px(20.0))
        .rounded(px(12.0))
        .bg(card_background(theme, is_dark))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .child(
            div()
                .text_size(px(13.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(title),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme.text_muted)
                .child(subtitle),
        )
        .into_any_element()
}
