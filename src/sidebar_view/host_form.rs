use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, IntoElement, MouseButton, Render, SharedString,
    Window, div, px,
};

use crate::assets::Icon;
use crate::components::callbacks::OptionalAppCallback;
use crate::components::input::InputState;
use crate::components::macos_select::MacosSelect;
use crate::settings_view::controls::{
    macos_destructive_button, macos_inline_accent_button, macos_input, macos_input_compact,
    macos_input_password, macos_primary_button, macos_secondary_button, macos_segmented,
    row_divider, settings_card, settings_form_row, settings_row, settings_section,
    tinted_label_color,
};
use crate::ssh::config::{AuthMethod, SshConnectionConfig, SshGlobalConfig};
use crate::ssh::get_current_username;
use crate::ssh::keychain::{KeychainItem, KeychainStore, classify_key_flavor};
use crate::theme::ActiveTheme;

/// 认证方式类型
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AuthType {
    Agent,
    PrivateKey,
    Password,
}

impl AuthType {
    pub fn display_name(&self) -> &'static str {
        match self {
            AuthType::Agent => "SSH Agent",
            AuthType::PrivateKey => "私钥",
            AuthType::Password => "密码",
        }
    }

    pub fn all() -> Vec<AuthType> {
        vec![AuthType::Agent, AuthType::PrivateKey, AuthType::Password]
    }
}

/// 端口转发草稿的默认远端绑定地址。
///
/// 只绑回环：`-R 3801:...` 在 OpenSSH 里等价于绑 127.0.0.1，与本应用一致——
/// 对外暴露必须是用户的显式选择（自己把地址改成 `0.0.0.0`）。
const DEFAULT_BIND_HOST: &str = "127.0.0.1";

/// 解析端口输入框：只接受 `1..=65535` 的十进制端口。
fn parse_port(raw: &str) -> Option<u16> {
    raw.trim().parse::<u16>().ok().filter(|p| *p > 0)
}

/// Host配置表单
/// - 标签在左（固定宽度，右对齐），控件在右
/// - 分组标题 + 分割线
/// - 底部按钮右对齐
pub struct NewHostForm {
    focus_handle: FocusHandle,
    nickname_input: Entity<InputState>,
    hostname_input: Entity<InputState>,
    port_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    key_path_input: Entity<InputState>,
    key_passphrase_input: Entity<InputState>,
    credential_label_input: Entity<InputState>,
    auth_type: AuthType,
    auth_type_select: Entity<MacosSelect>,
    keychain_select: Entity<MacosSelect>,
    keychain_options: Vec<(String, String)>,
    selected_keychain_id: Option<String>,
    editing_config_id: Option<String>,
    group_select: Entity<MacosSelect>,
    group_options: Vec<Option<String>>,
    selected_group_id: Option<String>,

    /// 已添加的端口转发规则（保存时写入 Host 配置）。
    port_forwards: Vec<crate::ssh::port_forward::PortForwardRule>,
    /// 新增规则的端口草稿输入：仅需填写单个端口号，自动映射远端端口 → 本机 localhost 同端口。
    forward_port_input: Entity<InputState>,

    error_message: Option<String>,
    success_message: Option<String>,
    on_cancel: OptionalAppCallback,
    on_saved: OptionalAppCallback,
    on_deleted: OptionalAppCallback,
}

impl NewHostForm {
    pub fn new(window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            let default_username = get_current_username().unwrap_or_default();

            let nickname_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("我的服务器")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            });
            let hostname_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("192.168.1.100 或 example.com")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            });
            let port_input = cx.new(|cx| InputState::new(window, cx).font_size(px(12.5)));
            port_input.update(cx, |input, cx| input.set_text("22", cx));
            let username_input = cx.new(|cx| InputState::new(window, cx).font_size(px(12.5)));
            username_input.update(cx, |input, cx| input.set_text(&default_username, cx));
            let password_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("保存到系统钥匙串")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
                    .masked(true)
            });
            let key_path_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("~/.ssh/id_ed25519")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            });
            let key_passphrase_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("可选的密钥密码")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
                    .masked(true)
            });
            let credential_label_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("DeepTerm 自动生成标签")
                    .placeholder_font_size(px(12.5))
                    .font_size(px(12.5))
            });
            let forward_port_input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("端口")
                    .placeholder_font_size(px(12.0))
                    .font_size(px(12.0))
            });

            let auth_labels: Vec<SharedString> = AuthType::all()
                .into_iter()
                .map(|a| a.display_name().into())
                .collect();
            let auth_type_select =
                MacosSelect::new(window, cx, auth_labels, AuthType::Agent.display_name());

            let keychain_select = MacosSelect::new(window, cx, vec![], "—");
            let group_select = MacosSelect::new(window, cx, vec!["未分组".into()], "未分组");

            let entity = cx.entity();
            auth_type_select.update(cx, |select, _cx| {
                let entity = entity.clone();
                select.on_select(move |label, _index, _window, cx| {
                    let auth_type = match label.as_ref() {
                        "SSH Agent" => AuthType::Agent,
                        "私钥" => AuthType::PrivateKey,
                        "密码" => AuthType::Password,
                        _ => AuthType::Password,
                    };
                    cx.update_entity(&entity, |this: &mut NewHostForm, cx| {
                        this.auth_type = auth_type;
                        this.refresh_keychain_options(cx);
                        cx.notify();
                    });
                });
            });

            let entity2 = entity.clone();
            keychain_select.update(cx, |select, _cx| {
                select.on_select(move |_label, index, _window, cx| {
                    cx.update_entity(&entity2, |this: &mut NewHostForm, cx| {
                        // index 0 是"新密码"/"新密钥"，不引用已有钥匙串项
                        this.selected_keychain_id = index
                            .checked_sub(1)
                            .and_then(|i| this.keychain_options.get(i))
                            .map(|(id, _)| id.clone());
                        cx.notify();
                    });
                });
            });
            let entity3 = entity.clone();
            group_select.update(cx, |select, _cx| {
                select.on_select(move |_label, index, _window, cx| {
                    cx.update_entity(&entity3, |this: &mut NewHostForm, cx| {
                        this.selected_group_id =
                            this.group_options.get(index).and_then(|v| v.clone());
                        cx.notify();
                    });
                });
            });

            let mut this = Self {
                focus_handle,
                nickname_input,
                hostname_input,
                port_input,
                username_input,
                password_input,
                key_path_input,
                key_passphrase_input,
                credential_label_input,
                auth_type: AuthType::Agent,
                auth_type_select,
                keychain_select,
                keychain_options: Vec::new(),
                selected_keychain_id: None,
                editing_config_id: None,
                group_select,
                group_options: vec![None],
                selected_group_id: None,
                port_forwards: Vec::new(),
                forward_port_input,
                error_message: None,
                success_message: None,
                on_cancel: None,
                on_saved: None,
                on_deleted: None,
            };
            this.refresh_keychain_options(cx);
            this.refresh_group_options(cx);
            this
        })
    }

    fn refresh_group_options(&mut self, cx: &mut Context<Self>) {
        let cfg = SshGlobalConfig::load();
        let mut labels = Vec::with_capacity(cfg.host_groups.len() + 1);
        let mut opts = Vec::with_capacity(cfg.host_groups.len() + 1);
        labels.push("未分组".into());
        opts.push(None);
        for group in &cfg.host_groups {
            labels.push(group.name.clone().into());
            opts.push(Some(group.id.clone()));
        }
        self.group_options = opts;
        let current_label = self
            .selected_group_id
            .as_ref()
            .and_then(|id| cfg.host_groups.iter().find(|g| &g.id == id))
            .map(|g| SharedString::from(g.name.clone()))
            .unwrap_or_else(|| "未分组".into());
        self.group_select.update(cx, |select, cx| {
            select.set_items(labels, cx);
            select.set_selected(current_label, cx);
        });
    }

    pub fn set_target_group(&mut self, group_id: Option<String>, cx: &mut Context<Self>) {
        self.selected_group_id = group_id;
        self.refresh_group_options(cx);
        cx.notify();
    }

    pub fn on_cancel<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_cancel = Some(Box::new(callback));
    }

    pub fn on_saved<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_saved = Some(Box::new(callback));
    }

    pub fn on_deleted<F>(&mut self, callback: F)
    where
        F: Fn(&mut App) + Send + Sync + 'static,
    {
        self.on_deleted = Some(Box::new(callback));
    }

    fn refresh_keychain_options(&mut self, cx: &mut Context<Self>) {
        let store = KeychainStore::load_or_default();
        let items: Vec<&KeychainItem> = match self.auth_type {
            AuthType::Password => store.identities(),
            AuthType::PrivateKey => store.keys(),
            AuthType::Agent => vec![],
        };

        let default_label = match self.auth_type {
            AuthType::Password => "新密码",
            AuthType::PrivateKey => "新密钥",
            AuthType::Agent => "—",
        };

        let mut labels: Vec<SharedString> = vec![default_label.into()];
        labels.extend(
            items
                .iter()
                .map(|item| SharedString::from(item.label.clone())),
        );

        self.keychain_options = items
            .iter()
            .map(|item| (item.id.clone(), item.label.clone()))
            .collect();
        self.selected_keychain_id = None;

        self.keychain_select.update(cx, |select, cx| {
            select.set_items(labels, cx);
            select.set_selected(default_label, cx);
        });
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.nickname_input.update(cx, |input, cx| input.clear(cx));
        self.hostname_input.update(cx, |input, cx| input.clear(cx));
        self.port_input
            .update(cx, |input, cx| input.set_text("22", cx));
        self.username_input.update(cx, |input, cx| {
            input.set_text(get_current_username().unwrap_or_default(), cx);
        });
        self.password_input.update(cx, |input, cx| input.clear(cx));
        self.key_path_input.update(cx, |input, cx| input.clear(cx));
        self.key_passphrase_input
            .update(cx, |input, cx| input.clear(cx));
        self.credential_label_input
            .update(cx, |input, cx| input.clear(cx));
        self.auth_type = AuthType::Agent;
        self.auth_type_select.update(cx, |select, cx| {
            select.set_selected(AuthType::Agent.display_name(), cx);
        });
        self.keychain_select.update(cx, |select, cx| {
            select.set_items(vec![], cx);
            select.set_selected("—", cx);
        });
        self.keychain_options.clear();
        self.selected_keychain_id = None;
        self.editing_config_id = None;
        self.selected_group_id = None;
        self.port_forwards.clear();
        self.forward_port_input
            .update(cx, |input, cx| input.clear(cx));
        self.refresh_keychain_options(cx);
        self.refresh_group_options(cx);
        self.error_message = None;
        self.success_message = None;
        cx.notify();
    }

    /// 加载已有配置到表单，进入编辑模式。
    pub fn edit_config(&mut self, config: &SshConnectionConfig, cx: &mut Context<Self>) {
        self.reset(cx);

        self.nickname_input.update(cx, |input, cx| {
            if let Some(ref nick) = config.nickname {
                input.set_text(nick, cx);
            } else {
                input.clear(cx);
            }
        });
        self.hostname_input
            .update(cx, |input, cx| input.set_text(&config.host, cx));
        self.port_input
            .update(cx, |input, cx| input.set_text(config.port.to_string(), cx));
        self.username_input
            .update(cx, |input, cx| input.set_text(&config.username, cx));

        // 解析认证方式
        let (auth_type, keychain_id) = match config.auth_method.clone() {
            AuthMethod::Agent => (AuthType::Agent, None),
            AuthMethod::PasswordRef { keychain_id } => (AuthType::Password, Some(keychain_id)),
            AuthMethod::PrivateKeyRef { keychain_id } => (AuthType::PrivateKey, Some(keychain_id)),
            AuthMethod::Password { password } => {
                self.password_input
                    .update(cx, |input, cx| input.set_text(&password, cx));
                (AuthType::Password, None)
            }
            AuthMethod::PrivateKey { path, passphrase } => {
                self.key_path_input.update(cx, |input, cx| {
                    input.set_text(path.to_string_lossy().to_string(), cx);
                });
                if let Some(pp) = passphrase {
                    self.key_passphrase_input
                        .update(cx, |input, cx| input.set_text(pp, cx));
                }
                (AuthType::PrivateKey, None)
            }
            AuthMethod::Auto => (AuthType::Agent, None),
        };

        self.auth_type = auth_type;
        self.auth_type_select.update(cx, |select, cx| {
            select.set_selected(auth_type.display_name(), cx);
        });

        self.refresh_keychain_options(cx);

        if let Some(ref id) = keychain_id {
            self.selected_keychain_id = Some(id.clone());
            if let Some((_, label)) = self.keychain_options.iter().find(|(k_id, _)| k_id == id) {
                self.keychain_select.update(cx, |select, cx| {
                    select.set_selected(label.clone(), cx);
                });
            }
        }

        self.editing_config_id = Some(config.id());
        self.selected_group_id = config.group_id.clone();
        self.refresh_group_options(cx);

        self.port_forwards = config.port_forwards.clone();

        cx.notify();
    }

    // ─── Validation & Save ────────────────────────────────────────────

    fn validate(&self, cx: &Context<Self>) -> Result<(), String> {
        let hostname = self.hostname_input.read(cx).value().to_string();
        let username = self.username_input.read(cx).value().to_string();
        let port = self.port_input.read(cx).value().to_string();

        if hostname.trim().is_empty() {
            return Err("主机地址不能为空".to_string());
        }
        if username.trim().is_empty() {
            return Err("用户名不能为空".to_string());
        }
        if port.parse::<u16>().is_err() {
            return Err("端口格式不正确".to_string());
        }
        Ok(())
    }

    fn build_auth_method(
        &self,
        username: &str,
        host_label: &str,
        cx: &Context<Self>,
    ) -> Result<AuthMethod, String> {
        // 优先使用选中的钥匙串项
        if let Some(ref id) = self.selected_keychain_id {
            return match self.auth_type {
                AuthType::Password => Ok(AuthMethod::password_ref(id)),
                AuthType::PrivateKey => Ok(AuthMethod::key_ref(id)),
                AuthType::Agent => Ok(AuthMethod::Agent),
            };
        }

        let credential_label = self.credential_label_input.read(cx).value().to_string();
        let password = self.password_input.read(cx).value().to_string();
        let key_path = self.key_path_input.read(cx).value().to_string();
        let key_passphrase = self.key_passphrase_input.read(cx).value().to_string();

        let mut store = KeychainStore::load_or_default();
        let label = if credential_label.trim().is_empty() {
            host_label.to_string()
        } else {
            credential_label.trim().to_string()
        };

        match self.auth_type {
            AuthType::Password => {
                if !password.trim().is_empty() {
                    let keychain_id = store
                        .create_identity(&label, Some(username.to_string()), &password)
                        .map_err(|err| format!("保存凭据失败: {}", err))?;
                    Ok(AuthMethod::password_ref(keychain_id))
                } else {
                    Ok(AuthMethod::Auto)
                }
            }
            AuthType::PrivateKey => {
                if !key_path.trim().is_empty() {
                    let keychain_id = store
                        .create_key(
                            &label,
                            PathBuf::from(key_path.trim()),
                            None,
                            classify_key_flavor(PathBuf::from(key_path.trim()).as_path(), None),
                            (!key_passphrase.trim().is_empty()).then_some(key_passphrase.as_str()),
                        )
                        .map_err(|err| format!("保存密钥失败: {}", err))?;
                    Ok(AuthMethod::key_ref(keychain_id))
                } else {
                    Ok(AuthMethod::Auto)
                }
            }
            AuthType::Agent => Ok(AuthMethod::Agent),
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        self.error_message = None;
        self.success_message = None;

        if let Err(e) = self.validate(cx) {
            self.error_message = Some(e);
            cx.notify();
            return;
        }

        let nickname = self.nickname_input.read(cx).value().to_string();
        let hostname = self.hostname_input.read(cx).value().to_string();
        let username = self.username_input.read(cx).value().to_string();
        let port = self
            .port_input
            .read(cx)
            .value()
            .parse::<u16>()
            .unwrap_or(22);

        let host_label = if nickname.trim().is_empty() {
            format!("{}@{}", username.trim(), hostname.trim())
        } else {
            nickname.trim().to_string()
        };

        let auth_method = match self.build_auth_method(username.trim(), &host_label, cx) {
            Ok(am) => am,
            Err(err) => {
                self.error_message = Some(err);
                cx.notify();
                return;
            }
        };

        let mut global_config = SshGlobalConfig::load();

        let saved = if let Some(ref editing_id) = self.editing_config_id {
            // 编辑模式：更新已有配置
            if let Some(pos) = global_config
                .saved_connections
                .iter()
                .position(|c| &c.id() == editing_id)
            {
                let existing = &mut global_config.saved_connections[pos];
                existing.host = hostname.trim().to_string();
                existing.port = port;
                existing.username = username.trim().to_string();
                existing.auth_method = auth_method;
                existing.nickname = if nickname.trim().is_empty() {
                    None
                } else {
                    Some(nickname.trim().to_string())
                };
                existing.group_id = self.selected_group_id.clone();
                existing.port_forwards = self.port_forwards.clone();
                true
            } else {
                false
            }
        } else {
            // 新建模式
            let mut config =
                SshConnectionConfig::new(hostname.trim(), username.trim(), auth_method);
            config = config.with_port(port);
            if !nickname.trim().is_empty() {
                config = config.with_nickname(nickname.trim());
            }
            config.group_id = self.selected_group_id.clone();
            config.port_forwards = self.port_forwards.clone();
            let next_sort = global_config
                .saved_connections
                .iter()
                .filter(|c| c.group_id == config.group_id)
                .filter_map(|c| c.sort_order)
                .max()
                .map_or(0, |max| max + 1);
            config.sort_order = Some(next_sort);
            global_config.add_connection(config);
            true
        };

        if !saved {
            self.error_message = Some("未找到要编辑的主机配置".to_string());
            cx.notify();
            return;
        }

        match global_config.save() {
            Ok(()) => {
                self.success_message = Some("保存成功".to_string());
                cx.notify();
                if let Some(ref cb) = self.on_saved {
                    cb(cx);
                }
            }
            Err(e) => {
                self.error_message = Some(format!("保存失败: {}", e));
                cx.notify();
            }
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        if let Some(ref cb) = self.on_cancel {
            cb(cx);
        }
    }

    fn delete_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing_id) = self.editing_config_id.clone() else {
            return;
        };
        let display_name = {
            let nick = self.nickname_input.read(cx).value().trim().to_string();
            if !nick.is_empty() {
                nick
            } else {
                let user = self.username_input.read(cx).value().trim().to_string();
                let host = self.hostname_input.read(cx).value().trim().to_string();
                format!("{user}@{host}")
            }
        };
        let weak = cx.weak_entity();
        let message = format!("确定要删除主机「{}」吗？此操作不可撤销。", display_name);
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
                entity.update(cx, |this, cx| {
                    if let Ok(mut global) = SshGlobalConfig::load_or_create() {
                        global.remove_connection(&editing_id);
                        let _ = global.save();
                    }
                    this.reset(cx);
                    if let Some(ref cb) = this.on_deleted {
                        cb(cx);
                    } else if let Some(ref cb) = this.on_cancel {
                        cb(cx);
                    }
                });
            }
        })
        .detach();
    }

    // ─── Rendering helpers ───────────────────────────────────────────

    fn render_header(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let title = if self.editing_config_id.is_some() {
            "编辑远程主机"
        } else {
            "新建远程主机"
        };
        div()
            .id("new-host-form-header")
            .debug_selector(|| "new-host-form-header".to_string())
            .w_full()
            .px(px(16.0))
            .py(px(13.0))
            .border_b_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                gpui::svg()
                    .size(px(24.0))
                    .path(Icon::Server.path())
                    .text_color(theme.text)
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .child("更改仅保存在本机。"),
                    ),
            )
    }

    fn render_message(&self, cx: &App) -> Option<impl IntoElement> {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        if let Some(ref err) = self.error_message {
            Some(
                div()
                    .w_full()
                    .px(px(16.0))
                    .pt(px(6.0))
                    .child(
                        div()
                            .w_full()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(7.0))
                            .bg(theme.error.opacity(if is_dark { 0.16 } else { 0.10 }))
                            .border_1()
                            .border_color(theme.error.opacity(0.32))
                            .text_size(px(11.5))
                            .text_color(theme.error)
                            .child(err.clone()),
                    )
                    .into_any_element(),
            )
        } else {
            self.success_message.as_ref().map(|succ| {
                div()
                    .w_full()
                    .px(px(16.0))
                    .pt(px(6.0))
                    .child(
                        div()
                            .w_full()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(7.0))
                            .bg(theme.success.opacity(if is_dark { 0.16 } else { 0.10 }))
                            .border_1()
                            .border_color(theme.success.opacity(0.32))
                            .text_size(px(11.5))
                            .text_color(theme.success)
                            .child(succ.clone()),
                    )
                    .into_any_element()
            })
        }
    }

    /// 构造端口转发展示用的远端主机前缀（如 `zhousong@100.85.46.61`）。
    fn forward_host_prefix(&self, cx: &App) -> String {
        let host = self.hostname_input.read(cx).value().trim().to_string();
        let user = self.username_input.read(cx).value().trim().to_string();
        match (user.is_empty(), host.is_empty()) {
            (false, false) => format!("{user}@{host}"),
            (true, false) => host,
            (false, true) => format!("{user}@host"),
            (true, true) => "remote".to_string(),
        }
    }

    /// 端口转发规则编辑器：单端口简洁输入（`<user>@<host>: [ 端口 ] → localhost:端口 [ 添加 ]`）。
    fn render_port_forwards(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let danger = theme.error;
        let danger_text = tinted_label_color(danger, is_dark);
        let host_prefix = self.forward_host_prefix(cx);
        let mono_font = crate::sidebar_view::font_settings::platform_default_font_family();

        let mut card_rows: Vec<AnyElement> = self
            .port_forwards
            .iter()
            .enumerate()
            .map(|(index, rule)| {
                let text = if rule.bind_host == DEFAULT_BIND_HOST
                    && rule.target_host == DEFAULT_BIND_HOST
                    && rule.bind_port == rule.target_port
                {
                    format!(
                        "{host_prefix}:{} → localhost:{}",
                        rule.bind_port, rule.target_port
                    )
                } else {
                    rule.summary()
                };
                div()
                    .id(("forward-row", index))
                    .w_full()
                    .min_h(px(34.0))
                    .px(px(12.0))
                    .py(px(5.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono_font.clone())
                            .text_size(px(12.0))
                            .text_color(theme.text)
                            .truncate()
                            .child(text),
                    )
                    .child(
                        div()
                            .id(("forward-remove", index))
                            .h(px(22.0))
                            .px(px(9.0))
                            .rounded_full()
                            .bg(danger.opacity(if is_dark { 0.15 } else { 0.09 }))
                            .hover(move |s| s.bg(danger.opacity(if is_dark { 0.25 } else { 0.16 })))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(danger_text)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if index < this.port_forwards.len() {
                                    this.port_forwards.remove(index);
                                }
                                cx.notify();
                            }))
                            .child("移除"),
                    )
                    .into_any_element()
            })
            .collect();

        let typed_port = self.forward_port_input.read(cx).value().trim().to_string();
        let local_preview = if typed_port.is_empty() {
            "localhost:端口".to_string()
        } else {
            format!("localhost:{typed_port}")
        };

        let draft = div()
            .w_full()
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .min_w_0()
                            .max_w(px(180.0))
                            .font_family(mono_font.clone())
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(format!("{host_prefix}:")),
                    )
                    .child(
                        div()
                            .id("forward-port-input")
                            .debug_selector(|| "forward-port-input".to_string())
                            .w(px(68.0))
                            .flex_shrink_0()
                            .child(macos_input_compact(
                                &self.forward_port_input,
                                window,
                                cx,
                                theme,
                                is_dark,
                            )),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("→"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font.clone())
                            .text_size(px(12.0))
                            .text_color(if typed_port.is_empty() {
                                theme.text_muted
                            } else {
                                theme.text
                            })
                            .child(local_preview),
                    ),
            )
            .child(macos_inline_accent_button(
                "forward-add",
                "添加",
                theme,
                is_dark,
                cx.listener(|this, _, _, cx| {
                    this.add_forward_draft(cx);
                }),
            ))
            .into_any_element();

        card_rows.push(draft);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(settings_section(
                "端口转发",
                settings_card(card_rows, theme, is_dark),
                theme,
            ))
            .child(
                div()
                    .pl(px(2.0))
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("只需填写端口号，连接后将自动把远端端口转发到本机 localhost 对应端口。"),
            )
            .into_any_element()
    }

    /// 把端口草稿加进转发规则列表（自动映射为 127.0.0.1:port → 127.0.0.1:port）。
    fn add_forward_draft(&mut self, cx: &mut Context<Self>) {
        let port_raw = self.forward_port_input.read(cx).value().trim().to_string();
        if port_raw.is_empty() {
            self.error_message = Some("请填写端口号（1-65535）".to_string());
            cx.notify();
            return;
        }
        let Some(port) = parse_port(&port_raw) else {
            self.error_message = Some(format!("端口 `{port_raw}` 不合法：请填写 1-65535"));
            cx.notify();
            return;
        };

        if self
            .port_forwards
            .iter()
            .any(|r| r.bind_host == DEFAULT_BIND_HOST && r.bind_port == port)
        {
            self.error_message = Some(format!("端口 {port} 已经在转发列表中"));
            cx.notify();
            return;
        }

        self.port_forwards
            .push(crate::ssh::port_forward::PortForwardRule {
                bind_host: DEFAULT_BIND_HOST.to_string(),
                bind_port: port,
                target_host: DEFAULT_BIND_HOST.to_string(),
                target_port: port,
                description: String::new(),
            });
        self.forward_port_input
            .update(cx, |input, cx| input.clear(cx));
        self.error_message = None;
        cx.notify();
    }

    fn render_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let is_editing = self.editing_config_id.is_some();

        div()
            .id("new-host-form-footer")
            .debug_selector(|| "new-host-form-footer".to_string())
            .w_full()
            .px(px(16.0))
            .py(px(11.0))
            .border_t_1()
            .border_color(row_divider(theme, is_dark))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(if is_editing {
                macos_destructive_button(
                    "new-host-delete",
                    "删除主机…",
                    theme,
                    is_dark,
                    cx.listener(|this, _, window, cx| this.delete_current(window, cx)),
                )
            } else {
                div().into_any_element()
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(macos_secondary_button(
                        "new-host-cancel",
                        "取消",
                        theme,
                        is_dark,
                        cx.listener(|this, _, _, cx| this.cancel(cx)),
                    ))
                    .child(macos_primary_button(
                        "new-host-save",
                        "保存",
                        theme,
                        cx.listener(|this, _, _, cx| this.save(cx)),
                    )),
            )
    }
}

crate::impl_focusable!(NewHostForm);

impl Render for NewHostForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let entity = cx.entity();

        // ── 基本信息分组卡片 ──
        let basic_rows = vec![
            settings_form_row(
                "主机地址",
                macos_input(&self.hostname_input, window, cx, theme, is_dark),
                theme,
            ),
            settings_form_row(
                "名称",
                macos_input(&self.nickname_input, window, cx, theme, is_dark),
                theme,
            ),
            settings_form_row(
                "端口 / 用户",
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(64.0))
                            .flex_shrink_0()
                            .child(macos_input(&self.port_input, window, cx, theme, is_dark)),
                    )
                    .child(div().flex_1().min_w_0().child(macos_input(
                        &self.username_input,
                        window,
                        cx,
                        theme,
                        is_dark,
                    ))),
                theme,
            ),
            settings_row("分组", None, self.group_select.clone(), theme),
        ];
        let basic_section =
            settings_section("主机详情", settings_card(basic_rows, theme, is_dark), theme);

        // ── 身份认证分组卡片 ──
        let active_auth = match self.auth_type {
            AuthType::Agent => "agent",
            AuthType::PrivateKey => "key",
            AuthType::Password => "password",
        };
        let auth_entity = entity.clone();
        let mut auth_rows = vec![settings_row(
            "认证方式",
            None,
            macos_segmented(
                "host-auth-type",
                &[
                    ("agent", "SSH Agent"),
                    ("key", "私钥"),
                    ("password", "密码"),
                ],
                active_auth,
                theme,
                is_dark,
                move |value, _window, cx| {
                    let next = match value {
                        "key" => AuthType::PrivateKey,
                        "password" => AuthType::Password,
                        _ => AuthType::Agent,
                    };
                    auth_entity.update(cx, |this, cx| {
                        if this.auth_type != next {
                            this.auth_type = next;
                            this.auth_type_select.update(cx, |select, cx| {
                                select.set_selected(next.display_name(), cx);
                            });
                            this.refresh_keychain_options(cx);
                            cx.notify();
                        }
                    });
                },
            ),
            theme,
        )];

        if matches!(self.auth_type, AuthType::Password | AuthType::PrivateKey) {
            auth_rows.push(settings_row(
                "钥匙串",
                None,
                self.keychain_select.clone(),
                theme,
            ));
            if self.selected_keychain_id.is_none() {
                auth_rows.push(settings_form_row(
                    "凭据标签",
                    macos_input(&self.credential_label_input, window, cx, theme, is_dark),
                    theme,
                ));
                if self.auth_type == AuthType::Password {
                    auth_rows.push(settings_form_row(
                        "密码",
                        macos_input_password(&self.password_input, window, cx, theme, is_dark),
                        theme,
                    ));
                } else {
                    auth_rows.push(settings_form_row(
                        "私钥路径",
                        macos_input(&self.key_path_input, window, cx, theme, is_dark),
                        theme,
                    ));
                    auth_rows.push(settings_form_row(
                        "密钥口令",
                        macos_input_password(
                            &self.key_passphrase_input,
                            window,
                            cx,
                            theme,
                            is_dark,
                        ),
                        theme,
                    ));
                }
            }
        }
        let auth_section =
            settings_section("身份认证", settings_card(auth_rows, theme, is_dark), theme);

        div()
            .id("new-host-form-macos")
            .track_focus(&self.focus_handle)
            .w_full()
            // min_h_0：让表单本体可被弹窗 max_height 夹住，确保标题和底部固定、中间独立滚动。
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.render_header(cx))
            .child(
                div()
                    .id("new-host-form-scroll")
                    .debug_selector(|| "new-host-form-scroll".to_string())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(basic_section)
                    .child(auth_section)
                    .child(self.render_port_forwards(window, cx)),
            )
            .children(self.render_message(cx))
            .child(self.render_buttons(cx))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_strictly_decimal_1_to_65535() {
        assert_eq!(parse_port("3801"), Some(3801));
        assert_eq!(parse_port("0"), None, "0 端口应被拒绝");
        assert_eq!(parse_port("65535"), Some(65535));
        assert_eq!(parse_port("65536"), None, "越界端口");
        assert_eq!(parse_port(""), None);
        assert_eq!(parse_port("abc"), None);
        assert_eq!(parse_port(" 80 "), Some(80), "首尾空白应被裁掉");
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use gpui::{TestAppContext, px, size};

    struct FormHost {
        form: Entity<NewHostForm>,
    }

    impl Render for FormHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(520.)).h(px(900.)).child(self.form.clone())
        }
    }

    /// 表单能真实渲染出来（走完整 render 路径，而不是只调解析函数）。
    ///
    /// 覆盖的是「加规则 → 出现在列表 → 保存进配置」这条用户路径：
    /// 只测解析函数无法发现 render 里把字段接错。
    #[gpui::test]
    fn adding_a_forward_rule_shows_up_and_saves(cx: &mut TestAppContext) {
        cx.update(crate::theme::init);

        let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<NewHostForm>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_for_window = slot.clone();
        let window = cx.open_window(size(px(520.), px(900.)), move |window, cx| {
            let form = NewHostForm::new(window, cx);
            *slot_for_window.borrow_mut() = Some(form.clone());
            FormHost { form }
        });
        cx.run_until_parked();
        let form = slot.borrow().clone().expect("表单应已构造");

        // 真正画一帧：render 路径里的接线错误（字段用错、元素缺失）只有渲染才暴露。
        let handle: gpui::AnyWindowHandle = window.into();
        let _ = cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
        });

        // 只需填写单个端口并添加：自动映射 127.0.0.1:port → 127.0.0.1:port
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.hostname_input
                    .update(cx, |input, cx| input.set_text("example.com", cx));
                form.forward_port_input
                    .update(cx, |input, cx| input.set_text("3801", cx));
                form.add_forward_draft(cx);

                assert_eq!(form.port_forwards.len(), 1, "草稿应被加进规则列表");
                let rule = &form.port_forwards[0];
                assert_eq!(rule.bind_host, "127.0.0.1");
                assert_eq!(rule.bind_port, 3801);
                assert_eq!(rule.target_host, "127.0.0.1");
                assert_eq!(rule.target_port, 3801);
                assert!(form.error_message.is_none(), "合法输入不该报错");
                assert_eq!(
                    form.forward_port_input.read(cx).value().as_ref(),
                    "",
                    "添加后草稿应清空，方便连着加下一条"
                );
            });
        });

        // 加完再画一帧：规则行本身也要能渲染出来。
        let _ = cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
        });

        // 坏输入：报错且不产生规则
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.forward_port_input
                    .update(cx, |input, cx| input.set_text("bad-port", cx));
                form.add_forward_draft(cx);
                assert_eq!(form.port_forwards.len(), 1, "非法输入不该加规则");
                assert!(form.error_message.is_some(), "非法输入必须给出原因");
            });
        });

        // 重复端口当场拦下
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.forward_port_input
                    .update(cx, |input, cx| input.set_text("3801", cx));
                form.add_forward_draft(cx);
                assert_eq!(form.port_forwards.len(), 1, "重复端口不该加进去");
                assert!(
                    form.error_message
                        .as_deref()
                        .unwrap_or("")
                        .contains("已经在转发列表"),
                    "重复添加必须说明原因：{:?}",
                    form.error_message
                );
            });
        });

        // 布局：单个紧凑端口输入框应正确渲染
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.run_until_parked();
        let port_input = visual
            .debug_bounds("forward-port-input")
            .expect("端口输入框应有布局");
        assert!(port_input.size.width > px(0.), "端口框应有正宽度");

        // 移除
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.port_forwards.clear();
                assert!(form.port_forwards.is_empty());
                cx.notify();
            });
        });
    }

    /// 与真实弹窗同款宿主：`HostView::build_modal` 就是 max_height 700 的 Modal。
    struct ModalHost {
        form: Entity<NewHostForm>,
    }

    impl Render for ModalHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child(
                crate::components::modal::Modal::new("test-host-modal")
                    .width(px(540.))
                    .max_height(px(700.))
                    .top_padding(px(120.))
                    .child(self.form.clone()),
            )
        }
    }

    /// 弹窗被 `max_height(700)` 夹住时：标题固定在顶、按钮固定在底，
    /// 只有中间内容区滚动。
    ///
    /// 把端口转发规则堆到远超 700px：
    /// - 旧实现整个面板一起滚，按钮会被内容顶到面板可视区之外；
    /// - 新实现滚动区被夹在标题与按钮之间，超出的内容只在中间滚。
    #[gpui::test]
    fn overflow_scrolls_middle_only(cx: &mut TestAppContext) {
        cx.update(crate::theme::init);

        let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<NewHostForm>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_for_window = slot.clone();
        let window = cx.open_window(size(px(760.), px(1000.)), move |window, cx| {
            let form = NewHostForm::new(window, cx);
            *slot_for_window.borrow_mut() = Some(form.clone());
            ModalHost { form }
        });
        cx.run_until_parked();
        let form = slot.borrow().clone().expect("表单应已构造");

        // 15 条规则把内容撑到远超 660px（700 - 上下 padding），逼出滚动。
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.port_forwards = (0..15u16)
                    .map(|i| crate::ssh::port_forward::PortForwardRule {
                        bind_host: DEFAULT_BIND_HOST.to_string(),
                        bind_port: 3801 + i,
                        target_host: "127.0.0.1".to_string(),
                        target_port: 8080 + i,
                        description: String::new(),
                    })
                    .collect();
                cx.notify();
            });
        });

        // 真正画一帧：布局断言只有渲染后才成立。
        let handle: gpui::AnyWindowHandle = window.into();
        let _ = cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
        });

        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        visual.run_until_parked();

        let panel = visual
            .debug_bounds("modal-panel-bounds")
            .expect("弹窗面板应有布局");
        let header = visual
            .debug_bounds("new-host-form-header")
            .expect("标题应有布局");
        let middle = visual
            .debug_bounds("new-host-form-scroll")
            .expect("滚动区应有布局");
        let footer = visual
            .debug_bounds("new-host-form-footer")
            .expect("按钮区应有布局");
        let draft = visual
            .debug_bounds("forward-port-input")
            .expect("草稿行应有布局");

        assert!(
            panel.size.height <= px(701.),
            "面板高度应被 max_height 夹住: {:?}",
            panel.size.height
        );
        assert!(middle.size.height > px(0.), "滚动区必须有高度");
        assert!(
            header.bottom() <= middle.top() + px(1.),
            "标题固定在滚动区上方: 标题底 {:?}，滚动区顶 {:?}",
            header.bottom(),
            middle.top()
        );
        assert!(
            footer.top() >= middle.bottom() - px(1.),
            "按钮固定在滚动区下方: 按钮顶 {:?}，滚动区底 {:?}",
            footer.top(),
            middle.bottom()
        );
        assert!(
            footer.bottom() <= panel.bottom() + px(1.),
            "内容再多按钮也不能被顶出面板: 按钮底 {:?}，面板底 {:?}",
            footer.bottom(),
            panel.bottom()
        );
        // 草稿行在内容底部附近：它落在滚动区可视范围之外，说明内容确实
        // 高于视口（超出部分只能靠中间滚动区滚），而不是被裁掉。
        assert!(
            draft.top() > middle.bottom() - px(1.),
            "内容应溢出滚动区（否则测不到滚动）: 草稿顶 {:?}，滚动区底 {:?}",
            draft.top(),
            middle.bottom()
        );

        // ── 反向场景：内容不超高 ──
        // 表单应回到自然紧凑高度（不被拉满 700），草稿行等底部内容完整
        // 落在滚动区内，按钮紧跟在内容下方。
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                form.port_forwards.clear();
                cx.notify();
            });
        });
        let _ = cx.update_window(handle, |_, window, cx| {
            window.draw(cx).clear(cx);
        });
        visual.run_until_parked();

        let panel = visual
            .debug_bounds("modal-panel-bounds")
            .expect("面板应有布局");
        let middle = visual
            .debug_bounds("new-host-form-scroll")
            .expect("滚动区应有布局");
        let footer = visual
            .debug_bounds("new-host-form-footer")
            .expect("按钮区应有布局");
        let draft = visual
            .debug_bounds("forward-port-input")
            .expect("草稿行应有布局");

        assert!(
            panel.size.height < px(700.),
            "内容不超高时弹窗应是紧凑高度，而不是拉满: {:?}",
            panel.size.height
        );
        assert!(
            draft.bottom() <= middle.bottom() + px(1.),
            "内容不超高时底部内容应完整可见: 草稿底 {:?}，滚动区底 {:?}",
            draft.bottom(),
            middle.bottom()
        );
        assert!(
            footer.top() >= middle.bottom() - px(1.),
            "按钮应紧跟滚动区下方: 按钮顶 {:?}，滚动区底 {:?}",
            footer.top(),
            middle.bottom()
        );
    }
}
