//! LSP Code Action 选择菜单。
//!
//! 对照 Winc 的快速修复菜单：`textDocument/codeAction` 往往一次返回多条动作
//! （首选修复、重构、整理导入、禁用项……）。此前这里只取首选/第一条并静默
//! 应用，用户既看不到还有哪些选择，也不知道为什么没反应。现在把完整响应
//! 排进 [`PopupMenu`]：方向键/回车/鼠标都能选，禁用项附带服务器给出的原因。
//!
//! 排序规则（稳定排序，保留服务器原始顺序）：
//! 1. 可用且首选；
//! 2. 其它可用动作；
//! 3. 禁用动作（含首选但禁用的——服务器明确说了现在不能选）。
//!
//! 纯数据处理拆成 [`order_actions`] / [`action_item`]，菜单构建只是薄封装，
//! 这样排序与展示字段可以直接单测。

use std::rc::Rc;

use gpui::{App, Entity, Window};
use lsp_types::{CodeActionOrCommand, CodeActionResponse};

use crate::components::menu::{PopupMenu, PopupMenuItem};

/// 动作被选中时的回调：排序后列表中的下标、动作本体与窗口/应用上下文。
type OnChoose = dyn Fn(usize, CodeActionOrCommand, &mut Window, &mut App);

/// 菜单里的一条动作展示信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionItem {
    pub title: String,
    pub preferred: bool,
    /// 服务器明确禁用时的原因；`Some` 表示该条目不可点击。
    pub disabled_reason: Option<String>,
}

/// 取动作的展示信息。
pub fn action_item(action: &CodeActionOrCommand) -> ActionItem {
    match action {
        CodeActionOrCommand::CodeAction(a) => ActionItem {
            title: a.title.clone(),
            preferred: a.is_preferred.unwrap_or(false),
            disabled_reason: a.disabled.as_ref().map(|d| d.reason.clone()),
        },
        CodeActionOrCommand::Command(c) => ActionItem {
            title: c.title.clone(),
            preferred: false,
            disabled_reason: None,
        },
    }
}

/// 按「可用优先、首选优先」稳定排序。
pub fn order_actions(mut actions: CodeActionResponse) -> CodeActionResponse {
    actions.sort_by_key(|action| {
        let item = action_item(action);
        (item.disabled_reason.is_some(), !item.preferred)
    });
    actions
}

/// 用动作列表构建可键盘/鼠标选择的菜单。
///
/// `on_choose` 收到的是**排序后**列表中的下标与动作本体；调用方据此关闭
/// 菜单并执行动作（惰性动作在确认时再 `codeAction/resolve`）。
pub fn build_menu(
    actions: CodeActionResponse,
    window: &mut Window,
    cx: &mut App,
    on_choose: impl Fn(usize, CodeActionOrCommand, &mut Window, &mut App) + 'static,
) -> Entity<PopupMenu> {
    let actions = order_actions(actions);
    let on_choose: Rc<OnChoose> = Rc::new(on_choose);

    let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
        let mut menu = menu.label("代码操作");
        for (index, action) in actions.into_iter().enumerate() {
            let item = action_item(&action);
            let mut menu_item = PopupMenuItem::new(item.title);
            if item.preferred {
                menu_item = menu_item.shortcut("首选");
            }
            if let Some(reason) = item.disabled_reason {
                // 禁用原因放在右侧提示位：不占标题空间，又解释清楚为什么点不了。
                menu_item = menu_item.disabled(true).shortcut(reason);
            } else {
                let on_choose = on_choose.clone();
                let chosen = action.clone();
                menu_item = menu_item.on_click(move |_, window, cx| {
                    on_choose(index, chosen.clone(), window, cx);
                });
            }
            menu = menu.item(menu_item);
        }
        menu
    });
    // 键盘直接按回车时应该执行第一项可用动作，而不是要求先按一次方向键。
    menu.update(cx, |menu, cx| menu.select_first_clickable(cx));
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{CodeAction, CodeActionDisabled, Command};

    fn code_action(title: &str, preferred: bool, disabled: Option<&str>) -> CodeActionOrCommand {
        CodeActionOrCommand::CodeAction(CodeAction {
            title: title.to_string(),
            kind: None,
            diagnostics: None,
            edit: None,
            command: None,
            is_preferred: preferred.then_some(true),
            disabled: disabled.map(|reason| CodeActionDisabled {
                reason: reason.to_string(),
            }),
            data: None,
        })
    }

    #[test]
    fn order_actions_prefers_enabled_then_preferred_and_is_stable() {
        let actions = vec![
            code_action("plain-1", false, None),
            code_action("disabled-1", false, Some("not now")),
            code_action("preferred-disabled", true, Some("stale")),
            code_action("preferred-1", true, None),
            CodeActionOrCommand::Command(Command {
                title: "command-1".into(),
                command: "cmd".into(),
                arguments: None,
            }),
            code_action("preferred-2", true, None),
            code_action("plain-2", false, None),
            code_action("disabled-2", false, Some("no")),
        ];
        let ordered = order_actions(actions);
        let got: Vec<String> = ordered.iter().map(|a| action_item(a).title).collect();
        assert_eq!(
            got,
            vec![
                "preferred-1",
                "preferred-2",
                "plain-1",
                "command-1",
                "plain-2",
                "preferred-disabled",
                "disabled-1",
                "disabled-2",
            ]
        );
    }

    #[test]
    fn action_item_exposes_title_preferred_and_disabled_reason() {
        let preferred = action_item(&code_action("Fix it", true, None));
        assert_eq!(preferred.title, "Fix it");
        assert!(preferred.preferred);
        assert_eq!(preferred.disabled_reason, None);

        let disabled = action_item(&code_action("Later", false, Some("busy")));
        assert!(!disabled.preferred);
        assert_eq!(disabled.disabled_reason.as_deref(), Some("busy"));

        let command = action_item(&CodeActionOrCommand::Command(Command {
            title: "Run".into(),
            command: "run".into(),
            arguments: None,
        }));
        assert_eq!(command.title, "Run");
        assert!(!command.preferred);
        assert_eq!(command.disabled_reason, None);
    }

    #[gpui::test]
    fn build_menu_orders_rows_and_selects_first_enabled_action(cx: &mut gpui::TestAppContext) {
        use crate::components::menu::PopupMenuItem;

        struct Host;
        impl gpui::Render for Host {
            fn render(
                &mut self,
                _: &mut Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::div()
            }
        }

        let slot = std::cell::RefCell::new(None);
        let (_host, cx) = cx.add_window_view(|window, cx| {
            let actions = vec![
                code_action("disabled", false, Some("not now")),
                code_action("plain", false, None),
                code_action("preferred", true, None),
            ];
            let menu = build_menu(actions, window, cx, |_, _, _, _| {});
            *slot.borrow_mut() = Some(menu);
            Host
        });
        let menu = slot.into_inner().expect("menu built");
        menu.read_with(cx, |menu, _| {
            let rows: Vec<(String, bool, Option<String>)> = menu
                .menu_items
                .iter()
                .filter_map(|item| match item {
                    PopupMenuItem::Item {
                        label,
                        disabled,
                        shortcut,
                        ..
                    } => Some((
                        label.to_string(),
                        *disabled,
                        shortcut.as_ref().map(|s| s.to_string()),
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(rows.len(), 3);
            assert_eq!(
                rows.iter()
                    .map(|(label, _, _)| label.as_str())
                    .collect::<Vec<_>>(),
                vec!["preferred", "plain", "disabled"]
            );
            assert_eq!(rows[0].2.as_deref(), Some("首选"));
            assert!(!rows[0].1);
            assert!(rows[2].1);
            assert_eq!(rows[2].2.as_deref(), Some("not now"));
            // menu_items[0] 是「代码操作」标签行，第一条动作在索引 1。
            assert_eq!(menu.selected_index(), Some(1));
        });
    }
}
