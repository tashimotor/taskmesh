//! Case-insensitive command palette modal (`⌘K`) over actions, views, accounts, and links.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::model::TriggerKind;
use tasktwine_service::dashboard::{DashboardSnapshot, should_show_apple_account};
use tasktwine_service::sync::SyncRequest;

use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::views::service_view::ServiceControlAction;
use crate::workspace::WorkspaceView;

/// Kind badge associated with an entry in the command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Action,
    View,
    Account,
    Link,
}

/// Concrete command executed when the user picks a palette item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    SyncCurrent,
    SyncAll,
    DryRun,
    FullSync,
    AddSyncLink,
    AddAccount,
    RunDiagnostics,
    RestartService,
    StopService,
    OpenRoute(Route),
}

/// Single searchable entry rendered inside the command palette modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub category: &'static str,
    pub keywords: Vec<String>,
    pub kind: CommandKind,
    pub action: CommandAction,
}

/// Builds the full list of command palette entries for the current workspace snapshot and route.
pub fn build_command_items(
    snapshot: Option<&DashboardSnapshot>,
    route: &Route,
    supports_apple: bool,
    supports_service: bool,
) -> Vec<CommandItem> {
    let mut items = vec![
        CommandItem {
            id: "action-sync-now".to_string(),
            title: "Sync now".to_string(),
            subtitle: match route {
                Route::Link { group_id } => format!("Synchronize active link '{group_id}'"),
                _ => "Synchronize all configured links".to_string(),
            },
            category: "Action",
            keywords: vec!["manual".into(), "run".into(), "sync".into()],
            kind: CommandKind::Action,
            action: CommandAction::SyncCurrent,
        },
        CommandItem {
            id: "action-sync-all".to_string(),
            title: "Sync all".to_string(),
            subtitle: "Synchronize every configured sync link".to_string(),
            category: "Action",
            keywords: vec!["all".into(), "run".into()],
            kind: CommandKind::Action,
            action: CommandAction::SyncAll,
        },
        CommandItem {
            id: "action-dry-run".to_string(),
            title: "Dry run".to_string(),
            subtitle: "Preview planned sync changes without writing".to_string(),
            category: "Action",
            keywords: vec!["preview".into(), "simulate".into()],
            kind: CommandKind::Action,
            action: CommandAction::DryRun,
        },
        CommandItem {
            id: "action-full-sync".to_string(),
            title: "Full sync".to_string(),
            subtitle: "Run a full reconciliation pass".to_string(),
            category: "Action",
            keywords: vec!["reconcile".into(), "full".into()],
            kind: CommandKind::Action,
            action: CommandAction::FullSync,
        },
        CommandItem {
            id: "action-add-link".to_string(),
            title: "Add sync link".to_string(),
            subtitle: "Connect two or more task lists".to_string(),
            category: "Action",
            keywords: vec!["create".into(), "group".into(), "new".into()],
            kind: CommandKind::Action,
            action: CommandAction::AddSyncLink,
        },
        CommandItem {
            id: "action-add-account".to_string(),
            title: "Add account".to_string(),
            subtitle: "Connect a Google Tasks account or Apple Reminders".to_string(),
            category: "Action",
            keywords: vec!["oauth".into(), "login".into(), "google".into()],
            kind: CommandKind::Action,
            action: CommandAction::AddAccount,
        },
        CommandItem {
            id: "action-run-diagnostics".to_string(),
            title: "Run diagnostics".to_string(),
            subtitle: "Execute Doctor checks across config, signing, and providers".to_string(),
            category: "Action",
            keywords: vec!["doctor".into(), "health".into(), "check".into()],
            kind: CommandKind::Action,
            action: CommandAction::RunDiagnostics,
        },
    ];

    if supports_service {
        items.push(CommandItem {
            id: "action-restart-service".to_string(),
            title: "Restart service".to_string(),
            subtitle: "Restart the installed background daemon".to_string(),
            category: "Action",
            keywords: vec!["daemon".into(), "launchd".into(), "reload".into()],
            kind: CommandKind::Action,
            action: CommandAction::RestartService,
        });
        items.push(CommandItem {
            id: "action-stop-service".to_string(),
            title: "Stop service".to_string(),
            subtitle: "Stop the running background daemon".to_string(),
            category: "Action",
            keywords: vec!["daemon".into(), "launchd".into(), "halt".into()],
            kind: CommandKind::Action,
            action: CommandAction::StopService,
        });
    }

    items.extend([
        CommandItem {
            id: "view-service-logs".to_string(),
            title: "View logs".to_string(),
            subtitle: "Open Service & Logs".to_string(),
            category: "View",
            keywords: vec!["service".into(), "daemon".into(), "launchd".into()],
            kind: CommandKind::View,
            action: CommandAction::OpenRoute(Route::ServiceLogs),
        },
        CommandItem {
            id: "view-settings".to_string(),
            title: "Settings".to_string(),
            subtitle: "Edit sync, security, and provider settings".to_string(),
            category: "View",
            keywords: vec!["config".into(), "preferences".into(), "toml".into()],
            kind: CommandKind::View,
            action: CommandAction::OpenRoute(Route::Settings),
        },
        CommandItem {
            id: "view-onboarding".to_string(),
            title: "Setup wizard".to_string(),
            subtitle: "Open the guided setup wizard".to_string(),
            category: "View",
            keywords: vec!["onboarding".into(), "init".into(), "wizard".into()],
            kind: CommandKind::View,
            action: CommandAction::OpenRoute(Route::Onboarding),
        },
    ]);

    if let Some(snap) = snapshot {
        for acct in &snap.google_accounts {
            items.push(CommandItem {
                id: format!("account-google-{}", acct.account),
                title: format!("google:{}", acct.account),
                subtitle: "Open Google account inspector".to_string(),
                category: "Account",
                keywords: vec!["account".into(), "google".into(), acct.account.clone()],
                kind: CommandKind::Account,
                action: CommandAction::OpenRoute(Route::GoogleAccount {
                    account: acct.account.clone(),
                }),
            });
        }
        if supports_apple
            && should_show_apple_account(snap.apple.used_by_groups, snap.apple.reminders_auth)
        {
            items.push(CommandItem {
                id: "account-apple-reminders".to_string(),
                title: "apple:reminders".to_string(),
                subtitle: "Open Apple Reminders inspector".to_string(),
                category: "Account",
                keywords: vec!["apple".into(), "reminders".into(), "eventkit".into()],
                kind: CommandKind::Account,
                action: CommandAction::OpenRoute(Route::AppleAccount),
            });
        }
        for link in &snap.links {
            let mut keywords = vec!["link".into(), "group".into()];
            keywords.extend(link.endpoints.iter().cloned());
            items.push(CommandItem {
                id: format!("link-{}", link.id),
                title: link.id.clone(),
                subtitle: link.endpoints.join(" ↔ "),
                category: "Sync Link",
                keywords,
                kind: CommandKind::Link,
                action: CommandAction::OpenRoute(Route::Link {
                    group_id: link.id.clone(),
                }),
            });
        }
    }

    items
}

fn score_command_item(item: &CommandItem, needle: &str) -> Option<u8> {
    let title = item.title.to_lowercase();
    if title == needle {
        return Some(0);
    }
    if title.starts_with(needle) {
        return Some(1);
    }
    if title.contains(needle) {
        return Some(2);
    }
    if item
        .keywords
        .iter()
        .any(|kw| kw.to_lowercase().contains(needle))
    {
        return Some(3);
    }
    if item.category.to_lowercase().contains(needle)
        || item.subtitle.to_lowercase().contains(needle)
    {
        return Some(4);
    }
    if is_subsequence(&title, needle) {
        return Some(5);
    }
    None
}

fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut query_chars = needle.chars();
    let Some(mut target) = query_chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            if let Some(next) = query_chars.next() {
                target = next;
            } else {
                return true;
            }
        }
    }
    false
}

/// Filters command items case-insensitively across titles, subtitles, categories, and keywords,
/// with ordered subsequence matching on titles.
pub fn filter_command_items<'a>(items: &'a [CommandItem], query: &str) -> Vec<&'a CommandItem> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return items.iter().collect();
    }

    let mut ranked: Vec<(u8, usize, &'a CommandItem)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| score_command_item(item, &needle).map(|score| (score, idx, item)))
        .collect();
    ranked.sort_by_key(|(score, idx, _)| (*score, *idx));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

fn execute_command(
    action: CommandAction,
    view_weak: &WeakEntity<WorkspaceView>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(view) = view_weak.upgrade() else {
        return;
    };
    view.update(cx, |ws, cx| match action {
        CommandAction::SyncCurrent => {
            let group_filter = match &ws.state.route {
                Route::Link { group_id } => Some(group_id.clone()),
                _ => None,
            };
            ws.trigger_sync(
                SyncRequest {
                    full: false,
                    dry_run: false,
                    allow_mass_delete: false,
                    group_filter,
                    trigger: TriggerKind::Manual,
                },
                window,
                cx,
            );
        }
        CommandAction::SyncAll => {
            ws.trigger_sync(
                SyncRequest {
                    full: false,
                    dry_run: false,
                    allow_mass_delete: false,
                    group_filter: None,
                    trigger: TriggerKind::Manual,
                },
                window,
                cx,
            );
        }
        CommandAction::DryRun => {
            let group_filter = match &ws.state.route {
                Route::Link { group_id } => Some(group_id.clone()),
                _ => None,
            };
            ws.trigger_sync(
                SyncRequest {
                    full: false,
                    dry_run: true,
                    allow_mass_delete: false,
                    group_filter,
                    trigger: TriggerKind::Manual,
                },
                window,
                cx,
            );
        }
        CommandAction::FullSync => {
            let group_filter = match &ws.state.route {
                Route::Link { group_id } => Some(group_id.clone()),
                _ => None,
            };
            ws.trigger_sync(
                SyncRequest {
                    full: true,
                    dry_run: false,
                    allow_mass_delete: false,
                    group_filter,
                    trigger: TriggerKind::Manual,
                },
                window,
                cx,
            );
        }
        CommandAction::AddSyncLink => ws.open_add_link_dialog(window, cx),
        CommandAction::AddAccount => ws.open_add_account_dialog(window, cx),
        CommandAction::RunDiagnostics => {
            ws.open_route_with_window(Route::Diagnostics, window, cx);
            ws.run_doctor_diagnostics(window, cx);
        }
        CommandAction::RestartService => {
            ws.perform_service_action(ServiceControlAction::Restart, window, cx);
        }
        CommandAction::StopService => {
            ws.perform_service_action(ServiceControlAction::Stop, window, cx);
        }
        CommandAction::OpenRoute(route) => {
            ws.open_route_with_window(route, window, cx);
        }
    });
}

struct CommandPaletteBody {
    palette: TaskTwinePalette,
    mono_font: SharedString,
    input: Entity<InputState>,
    items: Vec<CommandItem>,
    query: String,
    selected_index: usize,
    dialog_id: Rc<Cell<Option<DialogId>>>,
    view_weak: WeakEntity<WorkspaceView>,
    _input_subscription: Subscription,
}

impl CommandPaletteBody {
    fn close_and_run(&self, action: CommandAction, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog_id.get() {
            window.close_dialog_by_id(id, cx);
        } else {
            window.close_dialog(cx);
        }
        execute_command(action, &self.view_weak, window, cx);
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let filtered_len = filter_command_items(&self.items, &self.query).len();
        if filtered_len == 0 {
            return;
        }
        match key {
            "down" => {
                self.selected_index = (self.selected_index + 1) % filtered_len;
                window.prevent_default();
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                self.selected_index = if self.selected_index == 0 {
                    filtered_len - 1
                } else {
                    self.selected_index - 1
                };
                window.prevent_default();
                cx.stop_propagation();
                cx.notify();
            }
            "enter" => {
                if let Some(item) =
                    filter_command_items(&self.items, &self.query).get(self.selected_index)
                {
                    let action = item.action.clone();
                    window.prevent_default();
                    cx.stop_propagation();
                    self.close_and_run(action, window, cx);
                }
            }
            _ => {}
        }
    }
}

impl Render for CommandPaletteBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let filtered = filter_command_items(&self.items, &self.query);
        let selected_idx = if filtered.is_empty() {
            0
        } else {
            self.selected_index.min(filtered.len() - 1)
        };

        div()
            .w_full()
            .capture_key_down(cx.listener(Self::handle_key_down))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                Input::new(&self.input).small().cleanable(true).prefix(
                    Icon::new(IconName::Search)
                        .size(px(13.))
                        .text_color(palette.text_subtle_color()),
                ),
            )
            .child(
                div()
                    .id("command-palette-results")
                    .w_full()
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(palette.border_color())
                    .bg(palette.elevated_surface_color())
                    .flex()
                    .flex_col()
                    .when(filtered.is_empty(), |this| {
                        this.child(
                            div()
                                .px(px(12.))
                                .py(px(18.))
                                .text_size(px(12.5))
                                .text_color(palette.text_subtle_color())
                                .child("No matching commands."),
                        )
                    })
                    .children(filtered.into_iter().enumerate().map(|(idx, item)| {
                        let active = idx == selected_idx;
                        let action = item.action.clone();
                        let badge_label = match item.kind {
                            CommandKind::Action => "ACTION",
                            CommandKind::View => "VIEW",
                            CommandKind::Account => "ACCOUNT",
                            CommandKind::Link => "LINK",
                        };
                        div()
                            .id(SharedString::from(format!("cmd-item-{}", item.id)))
                            .w_full()
                            .px(px(10.))
                            .py(px(7.))
                            .bg(if active {
                                palette.element_bg_color()
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(move |style| style.bg(palette.element_hover_color()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_and_run(action.clone(), window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.5))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(12.5))
                                            .font_weight(if active {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::MEDIUM
                                            })
                                            .text_color(palette.text_color())
                                            .child(item.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.5))
                                            .text_color(palette.text_subtle_color())
                                            .child(item.subtitle.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.5))
                                    .py(px(1.5))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(palette.border_color())
                                    .font_family(self.mono_font.clone())
                                    .text_size(px(9.5))
                                    .text_color(palette.text_subtle_color())
                                    .child(badge_label),
                            )
                    })),
            )
            .child(
                div()
                    .font_family(self.mono_font.clone())
                    .text_size(px(10.5))
                    .text_color(palette.text_subtle_color())
                    .child("↑↓ navigate · ↵ run · esc close"),
            )
    }
}

/// Opens the `⌘K` command palette dialog using the workspace's persistent input state.
pub fn open_command_palette(
    view: &mut WorkspaceView,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let input = view.command_palette_input.clone();
    input.update(cx, |state, cx| {
        state.set_value("", window, cx);
    });

    let items = build_command_items(
        view.state.snapshot.as_ref(),
        &view.state.route,
        view.state.capabilities.supports_apple_reminders,
        view.state.capabilities.supports_background_service,
    );
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let view_weak = cx.entity().downgrade();
    let dialog_id_slot = Rc::new(Cell::new(None));
    let dialog_id_for_body = dialog_id_slot.clone();
    let initial_focus = Cell::new(true);
    let input_for_focus = input.clone();

    let body = cx.new(|cx| {
        let subscription =
            cx.subscribe(&input, |body: &mut CommandPaletteBody, input, event, cx| {
                match event {
                    InputEvent::Change => {
                        body.query = input.read(cx).value().to_string();
                        body.selected_index = 0;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        // Handled via `capture_key_down` where `&mut Window` is available.
                    }
                    _ => {}
                }
            });
        CommandPaletteBody {
            palette,
            mono_font,
            input: input.clone(),
            items,
            query: String::new(),
            selected_index: 0,
            dialog_id: dialog_id_for_body,
            view_weak,
            _input_subscription: subscription,
        }
    });

    let dialog_id = window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            input_for_focus.focus_handle(cx).focus(window, cx);
        }
        dialog
            .width(px(540.))
            .margin_top(px(84.))
            .overlay_closable(true)
            .keyboard(true)
            .title("Command Palette")
            .child(body.clone())
    });
    dialog_id_slot.set(Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use crate::state::Route;

    use super::{CommandAction, CommandItem, CommandKind, filter_command_items};

    fn item(
        id: &str,
        title: &str,
        subtitle: &str,
        category: &'static str,
        keywords: &[&str],
        kind: CommandKind,
        action: CommandAction,
    ) -> CommandItem {
        CommandItem {
            id: id.to_string(),
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            category,
            keywords: keywords.iter().map(|s| (*s).to_string()).collect(),
            kind,
            action,
        }
    }

    #[test]
    fn command_palette_filters_actions_accounts_and_links_case_insensitively() {
        let items = vec![
            item(
                "sync-now",
                "Sync now",
                "Synchronize active link",
                "Action",
                &["manual", "run"],
                CommandKind::Action,
                CommandAction::SyncCurrent,
            ),
            item(
                "doctor",
                "Run diagnostics",
                "Check config, signing, tokens, and providers",
                "Action",
                &["doctor", "health"],
                CommandKind::Action,
                CommandAction::RunDiagnostics,
            ),
            item(
                "acct-work",
                "google:work",
                "Open Google account inspector",
                "Account",
                &["oauth", "gmail"],
                CommandKind::Account,
                CommandAction::OpenRoute(Route::GoogleAccount {
                    account: "work".to_string(),
                }),
            ),
            item(
                "link-personal",
                "personal",
                "Open sync link",
                "Sync Link",
                &["google:personal", "apple"],
                CommandKind::Link,
                CommandAction::OpenRoute(Route::Link {
                    group_id: "personal".to_string(),
                }),
            ),
            item(
                "view-logs",
                "Service & Logs",
                "Manage background service and inspect logs",
                "View",
                &["daemon", "launchd"],
                CommandKind::View,
                CommandAction::OpenRoute(Route::ServiceLogs),
            ),
        ];

        let all_ids: Vec<&str> = filter_command_items(&items, "   ")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(
            all_ids,
            vec![
                "sync-now",
                "doctor",
                "acct-work",
                "link-personal",
                "view-logs"
            ]
        );

        let sync_ids: Vec<&str> = filter_command_items(&items, "SYNC")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(sync_ids, vec!["sync-now", "link-personal"]);

        let work_ids: Vec<&str> = filter_command_items(&items, "GOOGLE:WORK")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(work_ids, vec!["acct-work"]);

        let doctor_ids: Vec<&str> = filter_command_items(&items, "DoCtOr")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(doctor_ids, vec!["doctor"]);

        let fuzzy_ids: Vec<&str> = filter_command_items(&items, "rdiag")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(fuzzy_ids, vec!["doctor"]);

        let link_ids: Vec<&str> = filter_command_items(&items, "PERSONAL")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(link_ids, vec!["link-personal"]);

        let none_ids: Vec<&str> = filter_command_items(&items, "zzzz-missing")
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert!(none_ids.is_empty());
    }
}
