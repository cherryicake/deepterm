//! macOS System Settings 风格独立设置窗口。
//!
//! 布局对标 macOS 设置与 Rex 终端设置：
//! - 左侧导航栏：红绿灯拖拽区 + 胶囊搜索框 + 顶部状态卡 + 分组彩色圆角矩形图标列表
//! - 右侧内容区：`< | >` 历史导航胶囊 + 页面标题 + 分组圆角卡片与原生风格控件

pub(crate) mod controls;
pub mod folder_dialog;
pub mod host_form;
mod hosts_keychain;
pub mod hosts_view;
pub mod keychain_editor;
mod pages;

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    Context, Entity, FocusHandle, FontWeight, MouseButton, MouseMoveEvent, Render, ScrollHandle,
    SharedString, Subscription, Window, WindowControlArea, div, px,
};

use crate::assets::Icon;
use crate::components::input::{EditorInput, InputEvent, InputState};
use crate::components::macos_select::MacosSelect;
use crate::components::modal::ModalState;
use crate::settings::{
    FontState, MarkdownContent, SettingsStore, clean_font_choice, format_font_choice,
    platform_default_font_family,
};
use crate::theme::ActiveTheme;
use crate::workspace::client_decorations::client_side_decorations;

use controls::card_border;
use folder_dialog::FolderNameDialog;
use host_form::NewHostForm;
use keychain_editor::KeychainEditor;

const SIDEBAR_WIDTH: f32 = 220.0;
const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(400);
pub(super) const MARKDOWN_DEFAULT_FONT_LABEL: &str = "系统默认 (default)";

const WEIGHT_OPTIONS: &[(FontWeight, &str)] = &[
    (FontWeight::THIN, "Thin"),
    (FontWeight::EXTRA_LIGHT, "Extra Light"),
    (FontWeight::LIGHT, "Light"),
    (FontWeight::NORMAL, "Normal"),
    (FontWeight::MEDIUM, "Medium"),
    (FontWeight::SEMIBOLD, "Semibold"),
    (FontWeight::BOLD, "Bold"),
    (FontWeight::EXTRA_BOLD, "Extra Bold"),
    (FontWeight::BLACK, "Black"),
];

/// 设置窗口左侧导航页枚举。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingsPage {
    General,
    RemoteHosts,
    Keychain,
    Themes,
    Terminal,
    Editor,
    Markdown,
    Shortcuts,
    Developer,
}

impl SettingsPage {
    pub const ALL: &'static [Self] = &[
        Self::General,
        Self::RemoteHosts,
        Self::Keychain,
        Self::Themes,
        Self::Terminal,
        Self::Editor,
        Self::Markdown,
        Self::Shortcuts,
        Self::Developer,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::RemoteHosts => "远程主机",
            Self::Keychain => "钥匙串",
            Self::Themes => "主题",
            Self::Terminal => "终端",
            Self::Editor => "编辑器",
            Self::Markdown => "Markdown",
            Self::Shortcuts => "快捷键",
            Self::Developer => "开发者",
        }
    }

    pub fn icon_path(self) -> &'static str {
        match self {
            Self::General => "icons/settings/general.svg",
            Self::RemoteHosts => "icons/settings/remote_hosts.svg",
            Self::Keychain => "icons/settings/keychain.svg",
            Self::Themes => "icons/settings/themes.svg",
            Self::Terminal => "icons/settings/terminal.svg",
            Self::Editor => "icons/settings/editor.svg",
            Self::Markdown => "icons/settings/markdown.svg",
            Self::Shortcuts => "icons/settings/shortcuts.svg",
            Self::Developer => "icons/settings/developer.svg",
        }
    }

    /// 视觉分组编号，不同分组间保留 macOS 设置风格间距。
    pub fn group(self) -> u8 {
        match self {
            Self::General | Self::RemoteHosts | Self::Keychain => 0,
            Self::Themes => 1,
            Self::Terminal | Self::Editor | Self::Markdown => 2,
            Self::Shortcuts | Self::Developer => 3,
        }
    }

    /// 中英文搜索关键词，用于左侧搜索框实时过滤。
    pub fn matches_query(self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let haystack = match self {
            Self::General => "通用 general about 版本 配置 更新 检查更新 settings update check upgrade",
            Self::RemoteHosts => "远程主机 主机 服务器 ssh host hosts remote server 文件夹",
            Self::Keychain => "钥匙串 密钥 身份 凭据 私钥 密码 keychain key identity credential",
            Self::Themes => "主题 配色 外观 深色 浅色 theme appearance color scheme dark light",
            Self::Terminal => "终端 光标 回滚 字体 字号 行高 字重 terminal cursor scrollback shell font size line height weight",
            Self::Editor => "编辑器 缩进 换行 行号 折叠 vim 字体 字号 字重 editor tab wrap folding font size weight",
            Self::Markdown => "markdown md 专注 打字机 代码块 标题编号 字体 字号 行高 字重 阅读宽度 图片目录 智能标点 focus typewriter font size line height weight width assets punctuation",
            Self::Shortcuts => "快捷键 键位 shortcuts keymap keybinding cmd ctrl",
            Self::Developer => "开发者 诊断 调试 developer debug diagnostics",
        };
        haystack.contains(&q)
    }
}

/// 顶部 `< | >` 页面导航历史栈。
#[derive(Debug, Clone)]
pub struct NavHistory {
    entries: Vec<SettingsPage>,
    cursor: usize,
}

impl NavHistory {
    pub fn new(initial: SettingsPage) -> Self {
        Self {
            entries: vec![initial],
            cursor: 0,
        }
    }

    pub fn current(&self) -> SettingsPage {
        self.entries[self.cursor]
    }

    pub fn navigate(&mut self, page: SettingsPage) {
        if self.current() == page {
            return;
        }
        self.entries.truncate(self.cursor + 1);
        self.entries.push(page);
        self.cursor += 1;
    }

    pub fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }

    pub fn go_back(&mut self) -> bool {
        if self.can_go_back() {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn go_forward(&mut self) -> bool {
        if self.can_go_forward() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThemeAppearanceFilter {
    All,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsModalKind {
    None,
    Host,
    Folder,
    Keychain,
}

/// macOS 风格设置主窗口视图。
pub struct SettingsWindow {
    focus_handle: FocusHandle,
    pub(super) history: NavHistory,
    search_input: Entity<InputState>,
    search_query: String,
    pub(super) theme_appearance_filter: ThemeAppearanceFilter,
    pub(super) theme_search_input: Entity<InputState>,
    pub(super) theme_search_query: String,
    pub(super) host_search_input: Entity<InputState>,
    pub(super) host_search_query: String,
    pub(super) host_current_folder: Option<SharedString>,
    pub(super) keychain_search_input: Entity<InputState>,
    pub(super) keychain_search_query: String,
    pub(super) modal_state: Entity<ModalState>,
    pub(super) active_modal: SettingsModalKind,
    pub(super) host_form: Option<Entity<NewHostForm>>,
    pub(super) folder_dialog: Option<Entity<FolderNameDialog>>,
    pub(super) keychain_editor: Option<Entity<KeychainEditor>>,
    pub(super) font_select: Entity<MacosSelect>,
    pub(super) editor_font_select: Entity<MacosSelect>,
    pub(super) markdown_font_select: Entity<MacosSelect>,
    pub(super) weight_select: Entity<MacosSelect>,
    pub(super) editor_weight_select: Entity<MacosSelect>,
    pub(super) markdown_weight_select: Entity<MacosSelect>,
    pub(super) font_size_input: Entity<InputState>,
    pub(super) editor_size_input: Entity<InputState>,
    pub(super) markdown_size_input: Entity<InputState>,
    pub(super) markdown_line_height_input: Entity<InputState>,
    pub(super) markdown_reading_width_input: Entity<InputState>,
    pub(super) markdown_assets_dir_input: Entity<InputState>,
    pub(super) line_height_input: Entity<InputState>,
    pub(super) font_size_valid: bool,
    pub(super) editor_size_valid: bool,
    pub(super) markdown_size_valid: bool,
    pub(super) markdown_line_height_valid: bool,
    pub(super) markdown_reading_width_valid: bool,
    pub(super) line_height_valid: bool,
    sidebar_scroll: ScrollHandle,
    content_scroll: ScrollHandle,
    should_move: bool,
    last_click_time: Option<Instant>,
    _subscriptions: Vec<Subscription>,
}

fn weight_label_for(weight: f32) -> String {
    WEIGHT_OPTIONS
        .iter()
        .find(|(w, _)| (w.0 - weight).abs() < 0.5)
        .map(|(_, l)| (*l).to_string())
        .unwrap_or_else(|| "Normal".to_string())
}

impl SettingsWindow {
    pub fn new(initial_page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索设置")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });

        let theme_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索主题名称或描述...")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });

        let host_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索主机名、地址、用户名或文件夹...")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });

        let keychain_search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索密钥名称、指纹或身份...")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });

        let modal_state = cx.new(|_| ModalState::new());

        let font_settings = FontState::global(cx).settings.clone();
        let default_font = platform_default_font_family().to_string();
        let fallback_fonts = [
            "Menlo",
            "Monaco",
            "Consolas",
            "Courier New",
            "JetBrains Mono",
            "Fira Code",
            "Source Code Pro",
            "Hack",
            "DejaVu Sans Mono",
            "SF Mono",
        ];
        let default_font_choices: Vec<SharedString> =
            std::iter::once(format_font_choice(&default_font, true).into())
                .chain(
                    fallback_fonts
                        .into_iter()
                        .filter(|f| *f != default_font.as_str())
                        .map(|f| f.into()),
                )
                .collect();

        let term_selected = if font_settings.terminal_font_family == default_font {
            format_font_choice(&default_font, true)
        } else {
            font_settings.terminal_font_family.clone()
        };
        let font_select = MacosSelect::new(window, cx, default_font_choices.clone(), term_selected);
        font_select.update(cx, |select, _| {
            select.on_select(|family, _idx, _window, cx| {
                let family = clean_font_choice(&family).to_string();
                FontState::update(cx, |s| s.terminal_font_family = family);
            });
        });

        let editor_selected = if font_settings.editor_font_family == default_font {
            format_font_choice(&default_font, true)
        } else {
            font_settings.editor_font_family.clone()
        };
        let editor_font_select =
            MacosSelect::new(window, cx, default_font_choices, editor_selected);
        editor_font_select.update(cx, |select, _| {
            select.on_select(|family, _idx, _window, cx| {
                let family = clean_font_choice(&family).to_string();
                FontState::update(cx, |s| s.editor_font_family = family);
            });
        });

        let md_font_choices: Vec<SharedString> =
            std::iter::once(MARKDOWN_DEFAULT_FONT_LABEL.into())
                .chain(fallback_fonts.into_iter().map(Into::into))
                .collect();
        let md_selected = if font_settings.markdown_font_family.is_empty() {
            MARKDOWN_DEFAULT_FONT_LABEL.to_string()
        } else {
            font_settings.markdown_font_family.clone()
        };
        let markdown_font_select = MacosSelect::new(window, cx, md_font_choices, md_selected);
        markdown_font_select.update(cx, |select, _| {
            select.on_select(|family, _idx, _window, cx| {
                let next = if family.as_ref() == MARKDOWN_DEFAULT_FONT_LABEL {
                    String::new()
                } else {
                    clean_font_choice(&family).to_string()
                };
                FontState::update(cx, |s| s.markdown_font_family = next);
            });
        });

        let weight_labels: Vec<SharedString> = WEIGHT_OPTIONS
            .iter()
            .map(|(_, label)| (*label).into())
            .collect();
        let weight_select = MacosSelect::new(
            window,
            cx,
            weight_labels.clone(),
            weight_label_for(font_settings.terminal_font_weight),
        );
        weight_select.update(cx, |select, _| {
            select.on_select(|label, _idx, _window, cx| {
                if let Some((weight, _)) =
                    WEIGHT_OPTIONS.iter().find(|(_, l)| *l == label.as_ref())
                {
                    FontState::update(cx, |s| s.terminal_font_weight = weight.0);
                }
            });
        });

        let editor_weight_select = MacosSelect::new(
            window,
            cx,
            weight_labels.clone(),
            weight_label_for(font_settings.editor_font_weight),
        );
        editor_weight_select.update(cx, |select, _| {
            select.on_select(|label, _idx, _window, cx| {
                if let Some((weight, _)) =
                    WEIGHT_OPTIONS.iter().find(|(_, l)| *l == label.as_ref())
                {
                    FontState::update(cx, |s| s.editor_font_weight = weight.0);
                }
            });
        });

        let markdown_weight_select = MacosSelect::new(
            window,
            cx,
            weight_labels,
            weight_label_for(font_settings.markdown_font_weight),
        );
        markdown_weight_select.update(cx, |select, _| {
            select.on_select(|label, _idx, _window, cx| {
                if let Some((weight, _)) =
                    WEIGHT_OPTIONS.iter().find(|(_, l)| *l == label.as_ref())
                {
                    FontState::update(cx, |s| s.markdown_font_weight = weight.0);
                }
            });
        });

        let font_size_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("18")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        font_size_input.update(cx, |input, cx| {
            input.set_text(format!("{}", font_settings.terminal_font_size), cx);
        });

        let editor_size_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("16")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        editor_size_input.update(cx, |input, cx| {
            input.set_text(format!("{}", font_settings.editor_font_size), cx);
        });

        let markdown_size_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("15")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        markdown_size_input.update(cx, |input, cx| {
            input.set_text(format!("{}", font_settings.markdown_font_size), cx);
        });

        let markdown_line_height_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1.55")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        markdown_line_height_input.update(cx, |input, cx| {
            input.set_text(format!("{:.2}", font_settings.markdown_line_height), cx);
        });

        let md_settings = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<MarkdownContent>())
            .cloned()
            .unwrap_or_default();

        let markdown_reading_width_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("780")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        markdown_reading_width_input.update(cx, |input, cx| {
            input.set_text(format!("{:.0}", md_settings.reading_width), cx);
        });

        let markdown_assets_dir_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("<文件名>.assets")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        if !md_settings.image_assets_dir.is_empty() {
            markdown_assets_dir_input.update(cx, |input, cx| {
                input.set_text(md_settings.image_assets_dir.clone(), cx);
            });
        }

        let line_height_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1.3")
                .placeholder_font_size(px(12.5))
                .font_size(px(12.5))
        });
        line_height_input.update(cx, |input, cx| {
            input.set_text(format!("{}", font_settings.terminal_line_height), cx);
        });

        let mut this = Self {
            focus_handle,
            history: NavHistory::new(initial_page),
            search_input,
            search_query: String::new(),
            theme_appearance_filter: ThemeAppearanceFilter::All,
            theme_search_input,
            theme_search_query: String::new(),
            host_search_input,
            host_search_query: String::new(),
            host_current_folder: None,
            keychain_search_input,
            keychain_search_query: String::new(),
            modal_state,
            active_modal: SettingsModalKind::None,
            host_form: None,
            folder_dialog: None,
            keychain_editor: None,
            font_select,
            editor_font_select,
            markdown_font_select,
            weight_select,
            editor_weight_select,
            markdown_weight_select,
            font_size_input,
            editor_size_input,
            markdown_size_input,
            markdown_line_height_input,
            markdown_reading_width_input,
            markdown_assets_dir_input,
            line_height_input,
            font_size_valid: true,
            editor_size_valid: true,
            markdown_size_valid: true,
            markdown_line_height_valid: true,
            markdown_reading_width_valid: true,
            line_height_valid: true,
            sidebar_scroll: ScrollHandle::new(),
            content_scroll: ScrollHandle::new(),
            should_move: false,
            last_click_time: None,
            _subscriptions: Vec::new(),
        };

        this.load_system_fonts(window, cx);
        this.subscribe_inputs(cx);
        this
    }

    /// 供外部（如重复打开设置窗口时）切换到指定页面。
    pub fn navigate_to(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        self.history.navigate(page);
        cx.notify();
    }

    pub(super) fn nudge_terminal_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (FontState::global(cx).settings.terminal_font_size + delta).clamp(6.0, 72.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.font_size_valid = true;
        self.font_size_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded}"), cx);
        });
        FontState::update(cx, |s| s.terminal_font_size = rounded);
        cx.notify();
    }

    pub(super) fn nudge_editor_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (FontState::global(cx).settings.editor_font_size + delta).clamp(6.0, 72.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.editor_size_valid = true;
        self.editor_size_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded}"), cx);
        });
        FontState::update(cx, |s| s.editor_font_size = rounded);
        cx.notify();
    }

    pub(super) fn nudge_markdown_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (FontState::global(cx).settings.markdown_font_size + delta).clamp(6.0, 72.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.markdown_size_valid = true;
        self.markdown_size_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded}"), cx);
        });
        FontState::update(cx, |s| s.markdown_font_size = rounded);
        cx.notify();
    }

    pub(super) fn nudge_markdown_line_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (FontState::global(cx).settings.markdown_line_height + delta).clamp(1.0, 3.0);
        let rounded = (next * 100.0).round() / 100.0;
        self.markdown_line_height_valid = true;
        self.markdown_line_height_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded:.2}"), cx);
        });
        FontState::update(cx, |s| s.markdown_line_height = rounded);
        cx.notify();
    }

    pub(super) fn nudge_markdown_reading_width(&mut self, delta: f32, cx: &mut Context<Self>) {
        let current = cx
            .try_global::<SettingsStore>()
            .and_then(|s| s.get::<MarkdownContent>())
            .map(|m| m.reading_width)
            .unwrap_or_else(crate::settings::default_markdown_reading_width);
        let rounded = (current + delta).clamp(560.0, 1400.0).round();
        self.markdown_reading_width_valid = true;
        self.markdown_reading_width_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded:.0}"), cx);
        });
        SettingsStore::update_user(cx, |c| c.markdown.reading_width = rounded);
        cx.notify();
    }

    pub(super) fn nudge_line_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (FontState::global(cx).settings.terminal_line_height + delta).clamp(0.8, 3.0);
        let rounded = (next * 10.0).round() / 10.0;
        self.line_height_valid = true;
        self.line_height_input.update(cx, |input, cx| {
            input.set_text(format!("{rounded:.1}"), cx);
        });
        FontState::update(cx, |s| s.terminal_line_height = rounded);
        cx.notify();
    }

    fn load_system_fonts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_font = platform_default_font_family().to_string();
        let mut all_fonts: Vec<String> = window
            .text_system()
            .all_font_names()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        all_fonts.sort();
        all_fonts.dedup();

        let mut final_fonts: Vec<SharedString> =
            vec![format_font_choice(&default_font, true).into()];
        final_fonts.extend(
            all_fonts
                .iter()
                .filter(|f| f.as_str() != default_font.as_str())
                .cloned()
                .map(Into::into),
        );

        let mut md_fonts: Vec<SharedString> = vec![MARKDOWN_DEFAULT_FONT_LABEL.into()];
        md_fonts.extend(all_fonts.into_iter().map(Into::into));

        if !final_fonts.is_empty() {
            for select in [&self.font_select, &self.editor_font_select] {
                select.update(cx, |s, cx| s.set_items(final_fonts.clone(), cx));
            }
        }
        self.markdown_font_select
            .update(cx, |s, cx| s.set_items(md_fonts, cx));
    }

    fn subscribe_inputs(&mut self, cx: &mut Context<Self>) {
        let search_sub = cx.subscribe(
            &self.search_input.clone(),
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.search_query = this.search_input.read(cx).value().to_string();
                    // 搜索命中唯一页或当前页被滤掉时自动切到首个命中页
                    if !this.history.current().matches_query(&this.search_query)
                        && let Some(first) = SettingsPage::ALL
                            .iter()
                            .copied()
                            .find(|p| p.matches_query(&this.search_query))
                    {
                        this.history.navigate(first);
                    }
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(search_sub);

        let theme_search_sub = cx.subscribe(
            &self.theme_search_input.clone(),
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.theme_search_query = this.theme_search_input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(theme_search_sub);

        let host_search_sub = cx.subscribe(
            &self.host_search_input.clone(),
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.host_search_query = this.host_search_input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(host_search_sub);

        let keychain_search_sub = cx.subscribe(
            &self.keychain_search_input.clone(),
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.keychain_search_query =
                        this.keychain_search_input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(keychain_search_sub);

        let modal_sub = cx.observe(&self.modal_state.clone(), |_this, _, cx| {
            cx.notify();
        });
        self._subscriptions.push(modal_sub);

        if let Some(checker) = crate::updater::global_checker(cx) {
            let update_sub = cx.observe(&checker, |_this, _, cx| {
                cx.notify();
            });
            self._subscriptions.push(update_sub);
        }

        let term_size_sub = cx.subscribe(
            &self.font_size_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.font_size_input.read(cx).value().to_string();
                let (valid, size) = match text.trim().parse::<f32>() {
                    Ok(size) if (6.0..=72.0).contains(&size) => (true, Some(size)),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.font_size_valid {
                            this.font_size_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.font_size_valid = valid;
                        if let Some(size) = size {
                            FontState::update(cx, |s| s.terminal_font_size = size);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(term_size_sub);

        let editor_size_sub = cx.subscribe(
            &self.editor_size_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.editor_size_input.read(cx).value().to_string();
                let (valid, size) = match text.trim().parse::<f32>() {
                    Ok(size) if (6.0..=72.0).contains(&size) => (true, Some(size)),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.editor_size_valid {
                            this.editor_size_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.editor_size_valid = valid;
                        if let Some(size) = size {
                            FontState::update(cx, |s| s.editor_font_size = size);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(editor_size_sub);

        let md_size_sub = cx.subscribe(
            &self.markdown_size_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.markdown_size_input.read(cx).value().to_string();
                let (valid, size) = match text.trim().parse::<f32>() {
                    Ok(size) if (6.0..=72.0).contains(&size) => (true, Some(size)),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.markdown_size_valid {
                            this.markdown_size_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.markdown_size_valid = valid;
                        if let Some(size) = size {
                            FontState::update(cx, |s| s.markdown_font_size = size);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(md_size_sub);

        let md_lh_sub = cx.subscribe(
            &self.markdown_line_height_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.markdown_line_height_input.read(cx).value().to_string();
                let (valid, lh) = match text.trim().parse::<f32>() {
                    Ok(lh) if (1.0..=3.0).contains(&lh) => (true, Some(lh)),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.markdown_line_height_valid {
                            this.markdown_line_height_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.markdown_line_height_valid = valid;
                        if let Some(lh) = lh {
                            FontState::update(cx, |s| s.markdown_line_height = lh);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(md_lh_sub);

        let md_width_sub = cx.subscribe(
            &self.markdown_reading_width_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.markdown_reading_width_input.read(cx).value().to_string();
                let (valid, width) = match text.trim().parse::<f32>() {
                    Ok(w) if (560.0..=1400.0).contains(&w) => (true, Some(w.round())),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.markdown_reading_width_valid {
                            this.markdown_reading_width_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.markdown_reading_width_valid = valid;
                        if let Some(w) = width {
                            SettingsStore::update_user(cx, |c| c.markdown.reading_width = w);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(md_width_sub);

        let md_assets_sub = cx.subscribe(
            &self.markdown_assets_dir_input.clone(),
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let val = this
                        .markdown_assets_dir_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string();
                    SettingsStore::update_user(cx, |c| c.markdown.image_assets_dir = val);
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(md_assets_sub);

        let lh_sub = cx.subscribe(
            &self.line_height_input.clone(),
            |this, _, event: &InputEvent, cx| {
                let text = this.line_height_input.read(cx).value().to_string();
                let (valid, lh) = match text.trim().parse::<f32>() {
                    Ok(lh) if (0.8..=3.0).contains(&lh) => (true, Some(lh)),
                    _ => (false, None),
                };
                match event {
                    InputEvent::Change => {
                        if valid != this.line_height_valid {
                            this.line_height_valid = valid;
                            cx.notify();
                        }
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        this.line_height_valid = valid;
                        if let Some(lh) = lh {
                            FontState::update(cx, |s| s.terminal_line_height = lh);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
        self._subscriptions.push(lh_sub);
    }

    fn handle_macos_drag_press(&mut self, window: &mut Window) {
        let now = Instant::now();
        if let Some(prev) = self.last_click_time
            && now.duration_since(prev) < DOUBLE_CLICK_THRESHOLD
        {
            self.should_move = false;
            window.zoom_window();
            self.last_click_time = None;
            return;
        }
        self.last_click_time = Some(now);
        self.should_move = true;
    }

    fn render_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let is_macos = cfg!(target_os = "macos");
        let current = self.history.current();

        let sidebar_bg = if is_dark {
            cx.theme().island_frame_background()
        } else {
            theme.panel_background
        };

        let search_focused = self.search_input.read(cx).focus_handle.is_focused(window);
        let has_query = !self.search_query.is_empty();

        // 顶部留白：避让 macOS 红绿灯并支持拖拽移动窗口
        let top_drag = div()
            .w_full()
            .h(px(if is_macos { 46.0 } else { 14.0 }))
            .flex_none()
            .when(!is_macos, |this| {
                this.window_control_area(WindowControlArea::Drag)
            })
            .when(is_macos, |this| {
                this.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, _| this.handle_macos_drag_press(window)),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.should_move = false),
                )
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _| {
                    if ev.pressed_button.is_none() {
                        this.should_move = false;
                        return;
                    }
                    if this.should_move {
                        this.should_move = false;
                        window.start_window_move();
                    }
                }))
            });

        // 胶囊搜索框（复刻截图蓝色高亮焦点环 + 放大镜 + 清除按钮）
        let search_pill = div()
            .w_full()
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
                    .child(EditorInput::new(&self.search_input).small().transparent()),
            )
            .when(has_query, |this| {
                this.child(
                    div()
                        .id("clear-settings-search")
                        .size(px(16.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.search_query.clear();
                            this.search_input.update(cx, |input, cx| {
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

        // 顶部应用状态行（复刻截图 Server / Running 样式）
        let status_header = div()
            .w_full()
            .px(px(8.0))
            .py(px(6.0))
            .mt(px(8.0))
            .mb(px(8.0))
            .rounded(px(9.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                gpui::img(SharedString::new_static("icons/settings/server.svg"))
                    .size(px(30.0))
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("DeepTerm"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(format!("v{} · 本地运行中", env!("CARGO_PKG_VERSION"))),
                    ),
            );

        // 分组导航项列表
        let mut nav_list = div().w_full().flex().flex_col().gap(px(2.0));
        let mut prev_group: Option<u8> = None;

        for (idx, page) in SettingsPage::ALL.iter().copied().enumerate() {
            if !page.matches_query(&self.search_query) {
                continue;
            }
            if let Some(prev) = prev_group
                && prev != page.group()
            {
                nav_list = nav_list.child(div().h(px(10.0)));
            }
            prev_group = Some(page.group());

            let selected = current == page;
            let row = div()
                .id(("settings-nav-item", idx))
                .w_full()
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .when(selected, |this| {
                    this.bg(if is_dark {
                        theme.text.opacity(0.11)
                    } else {
                        gpui::white().opacity(0.95)
                    })
                })
                .when(!selected, |this| {
                    this.hover(move |style| style.bg(theme.text.opacity(0.05)))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.navigate_to(page, cx);
                }))
                .child(
                    gpui::img(SharedString::new_static(page.icon_path()))
                        .size(px(20.0))
                        .flex_none(),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(if selected {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(theme.text)
                        .child(page.title()),
                );

            nav_list = nav_list.child(row);
        }

        div()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(card_border(theme, is_dark))
            .px(px(12.0))
            .pb(px(14.0))
            .flex()
            .flex_col()
            .child(top_drag)
            .child(search_pill)
            .child(status_header)
            .child(
                div()
                    .id("settings-sidebar-scroll")
                    .track_scroll(&self.sidebar_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(nav_list),
            )
    }

    fn render_content_header(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().ui;
        let is_dark = cx.theme().appearance.is_dark();
        let is_macos = cfg!(target_os = "macos");
        let can_back = self.history.can_go_back();
        let can_forward = self.history.can_go_forward();
        let page_title = self.history.current().title();

        // `< | >` 历史导航胶囊（对齐 tab_bar 的 Liquid Glass 材质：无高亮描边，
        // 靠同色系竖向受光渐变 + 顶部柔和内反光 + 底部内暗边 + 双层悬浮投影塑造玻璃立体感）
        let shift_l = |c: gpui::Hsla, delta: f32| gpui::Hsla {
            l: (c.l + delta).clamp(0.0, 1.0),
            ..c
        };
        let glass_base = if is_dark {
            shift_l(theme.app_background, 0.055)
        } else {
            shift_l(theme.app_background, 0.015)
        };
        let glass_top = shift_l(glass_base, if is_dark { 0.045 } else { 0.03 });
        let glass_bottom = shift_l(glass_base, if is_dark { -0.025 } else { -0.035 });
        let glass_bg = gpui::linear_gradient(
            180.0,
            gpui::linear_color_stop(glass_top, 0.0),
            gpui::linear_color_stop(glass_bottom, 1.0),
        );
        let glass_divider = theme.text.opacity(if is_dark { 0.10 } else { 0.09 });
        let glass_hover = theme.text.opacity(if is_dark { 0.075 } else { 0.045 });
        let white: gpui::Hsla = gpui::rgb(0xffffff).into();
        let black: gpui::Hsla = gpui::rgb(0x000000).into();
        let glass_shadows = vec![
            // 近影收紧胶囊轮廓
            gpui::BoxShadow {
                color: theme.shadow.opacity(if is_dark { 0.48 } else { 0.16 }),
                offset: gpui::point(px(0.0), px(2.0)),
                blur_radius: px(8.0),
                spread_radius: px(-2.0),
                inset: false,
            },
            // 远影柔和悬空
            gpui::BoxShadow {
                color: theme.shadow.opacity(if is_dark { 0.30 } else { 0.09 }),
                offset: gpui::point(px(0.0), px(6.0)),
                blur_radius: px(16.0),
                spread_radius: px(-4.0),
                inset: false,
            },
            // 顶部极轻内受光（非高亮描边）
            gpui::BoxShadow {
                color: white.opacity(if is_dark { 0.08 } else { 0.45 }),
                offset: gpui::point(px(0.0), px(1.0)),
                blur_radius: px(0.5),
                spread_radius: px(0.0),
                inset: true,
            },
            // 顶部柔光薄雾（弧面玻璃折射感）
            gpui::BoxShadow {
                color: white.opacity(if is_dark { 0.045 } else { 0.20 }),
                offset: gpui::point(px(0.0), px(2.5)),
                blur_radius: px(4.0),
                spread_radius: px(0.0),
                inset: true,
            },
            // 底部内侧暗边（玻璃厚度立体感）
            gpui::BoxShadow {
                color: black.opacity(if is_dark { 0.28 } else { 0.07 }),
                offset: gpui::point(px(0.0), px(-2.0)),
                blur_radius: px(2.5),
                spread_radius: px(0.0),
                inset: true,
            },
        ];

        let nav_pill = div()
            .h(px(32.0))
            .rounded_full()
            .bg(glass_bg)
            .shadow(glass_shadows)
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("settings-nav-back")
                    .w(px(36.0))
                    .h_full()
                    .rounded_l_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(can_back, |this| {
                        this.cursor_pointer().hover(move |s| s.bg(glass_hover))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.history.go_back() {
                            cx.notify();
                        }
                    }))
                    .child(
                        gpui::svg()
                            .size(px(10.5))
                            .path(Icon::ChevronLeft.path())
                            .text_color(if can_back {
                                theme.text
                            } else {
                                theme.text_muted.opacity(0.42)
                            }),
                    ),
            )
            .child(div().w(px(1.0)).h(px(12.0)).rounded_full().bg(glass_divider))
            .child(
                div()
                    .id("settings-nav-forward")
                    .w(px(36.0))
                    .h_full()
                    .rounded_r_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(can_forward, |this| {
                        this.cursor_pointer().hover(move |s| s.bg(glass_hover))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.history.go_forward() {
                            cx.notify();
                        }
                    }))
                    .child(
                        gpui::svg()
                            .size(px(10.5))
                            .path(Icon::ChevronRight.path())
                            .text_color(if can_forward {
                                theme.text
                            } else {
                                theme.text_muted.opacity(0.42)
                            }),
                    ),
            );

        div()
            .w_full()
            .h(px(54.0))
            .flex_none()
            .px(px(20.0))
            .pt(px(4.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .when(!is_macos, |this| {
                this.window_control_area(WindowControlArea::Drag)
            })
            .when(is_macos, |this| {
                this.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, _| this.handle_macos_drag_press(window)),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.should_move = false),
                )
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _| {
                    if ev.pressed_button.is_none() {
                        this.should_move = false;
                        return;
                    }
                    if this.should_move {
                        this.should_move = false;
                        window.start_window_move();
                    }
                }))
            })
            .child(nav_pill)
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(page_title),
            )
    }
}

crate::impl_focusable!(SettingsWindow);

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().ui;
        let sidebar = self.render_sidebar(window, cx);
        let header = self.render_content_header(cx);
        let page_content = self.render_active_page(window, cx);

        let active_modal = self.build_active_modal(cx);
        let root = div()
            .relative()
            .size_full()
            .bg(theme.app_background)
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(
                        div()
                            .id("settings-content-scroll")
                            .track_scroll(&self.content_scroll)
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(20.0))
                            .pt(px(14.0))
                            .pb(px(24.0))
                            .child(page_content),
                    ),
            )
            .when_some(active_modal, |this, modal| this.child(modal));

        client_side_decorations(root, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::Assets;

    #[test]
    fn nav_history_back_forward_and_truncate() {
        let mut history = NavHistory::new(SettingsPage::Themes);
        assert_eq!(history.current(), SettingsPage::Themes);
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());

        history.navigate(SettingsPage::Terminal);
        history.navigate(SettingsPage::Markdown);
        assert_eq!(history.current(), SettingsPage::Markdown);
        assert!(history.can_go_back());
        assert!(!history.can_go_forward());

        assert!(history.go_back());
        assert_eq!(history.current(), SettingsPage::Terminal);
        assert!(history.can_go_forward());

        // 从中间导航到新页面应截断前进分支
        history.navigate(SettingsPage::Editor);
        assert_eq!(history.current(), SettingsPage::Editor);
        assert!(!history.can_go_forward());
        assert!(history.go_back());
        assert_eq!(history.current(), SettingsPage::Terminal);
    }

    #[test]
    fn search_query_matches_chinese_and_english_keywords() {
        assert!(SettingsPage::RemoteHosts.matches_query("远程主机"));
        assert!(SettingsPage::RemoteHosts.matches_query("ssh"));
        assert!(SettingsPage::Keychain.matches_query("钥匙串"));
        assert!(SettingsPage::Keychain.matches_query("keychain"));
        assert!(SettingsPage::Themes.matches_query("主题"));
        assert!(SettingsPage::Themes.matches_query("Dark"));
        assert!(SettingsPage::Terminal.matches_query("字体"));
        assert!(SettingsPage::Terminal.matches_query("字重"));
        assert!(SettingsPage::Editor.matches_query("字体"));
        assert!(SettingsPage::Editor.matches_query("weight"));
        assert!(SettingsPage::Markdown.matches_query("字体"));
        assert!(SettingsPage::Markdown.matches_query("font"));
        assert!(SettingsPage::Editor.matches_query("vim"));
        assert!(!SettingsPage::Terminal.matches_query("vim"));
    }

    #[test]
    fn every_settings_icon_is_embedded() {
        assert!(
            Assets::get("icons/settings/server.svg").is_some(),
            "missing icons/settings/server.svg"
        );
        for page in SettingsPage::ALL {
            let path = page.icon_path();
            assert!(Assets::get(path).is_some(), "missing embedded icon: {path}");
        }
    }
}
