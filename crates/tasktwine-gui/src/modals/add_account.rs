//! Add Account and Import Client Secret modal workflows.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px,
};
use tasktwine_core::config::{
    DEFAULT_GOOGLE_ACCOUNT, SnoozeSyncMode, SubtasksSqliteMode, validate_account_name,
};
use tasktwine_service::manage::{
    add_google_account, load_or_init_empty, select_token_store, update_google_client_secret,
};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{self, PermissionTarget, RemindersAccessState};

use crate::runtime::AppRuntime;
use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::views::account_view::RemoteListsState;
use crate::workspace::{DialogSubmitFn, ModalFooter, WorkspaceView, close_dialog_by_slot};

/// Provider kind offered by the Add Account modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddAccountProvider {
    Google,
    Apple,
}

/// Credential storage slot chosen when importing `client_secret.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientSecretSlot {
    #[default]
    SharedDefault,
    PerAccount,
}

/// Pure form draft validated before adding an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddAccountDraft {
    pub provider: AddAccountProvider,
    pub label: String,
    pub existing_accounts: Vec<String>,
    pub has_shared_default_secret: bool,
    pub secret_path: Option<PathBuf>,
    pub secret_slot: ClientSecretSlot,
    pub start_oauth: bool,
}

/// Validates an [`AddAccountDraft`] before persisting configuration or importing credentials.
pub fn validate_add_account_draft(draft: &AddAccountDraft) -> Result<(), String> {
    if draft.provider == AddAccountProvider::Apple {
        return Ok(());
    }

    let label = draft.label.trim();
    validate_account_name(label).map_err(|err| err.to_string())?;

    if draft
        .existing_accounts
        .iter()
        .any(|existing| existing == label)
    {
        return Err(format!("Google account '{label}' already exists."));
    }

    let has_secret_file = draft
        .secret_path
        .as_ref()
        .is_some_and(|path| !path.as_os_str().is_empty());
    if !draft.has_shared_default_secret && !has_secret_file {
        return Err(
            "Import a client_secret.json file because no shared default credentials were found."
                .to_string(),
        );
    }

    Ok(())
}

#[derive(Debug, Clone)]
struct SlotItem {
    label: SharedString,
    value: ClientSecretSlot,
}

impl SelectItem for SlotItem {
    type Value = ClientSecretSlot;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

fn slot_items(account_hint: &str) -> Vec<SlotItem> {
    let per_account_label = if account_hint.trim().is_empty() {
        "Per-account slot".to_string()
    } else {
        format!("Per-account ({})", account_hint.trim())
    };
    vec![
        SlotItem {
            label: per_account_label.into(),
            value: ClientSecretSlot::PerAccount,
        },
        SlotItem {
            label: "Shared default slot".into(),
            value: ClientSecretSlot::SharedDefault,
        },
    ]
}

/// Result state of probing whether shared `default` client credentials exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SharedDefaultSecretState {
    Checking,
    Present,
    Absent,
    Error(String),
}

impl SharedDefaultSecretState {
    fn from_probe_result(result: Result<bool, String>) -> Self {
        match result {
            Ok(true) => Self::Present,
            Ok(false) => Self::Absent,
            Err(err) => Self::Error(err),
        }
    }
}

struct SharedDefaultSecretProbe {
    existing_accounts: Vec<String>,
    shared_default: Result<bool, String>,
}

/// Returns the overwrite warning message for the selected credential storage slot.
pub(crate) fn shared_default_overwrite_warning(
    state: &SharedDefaultSecretState,
    secret_slot: ClientSecretSlot,
) -> Option<&'static str> {
    if secret_slot != ClientSecretSlot::SharedDefault {
        return None;
    }
    match state {
        SharedDefaultSecretState::Absent => None,
        SharedDefaultSecretState::Present => {
            Some("Saving to the shared default slot replaces existing default client credentials.")
        }
        SharedDefaultSecretState::Checking => Some(
            "Saving to the shared default slot may replace existing default client credentials (checking…).",
        ),
        SharedDefaultSecretState::Error(_) => Some(
            "Saving to the shared default slot may replace existing default client credentials (could not verify existing credentials).",
        ),
    }
}

/// Resolves the credential slot after the background probe finishes without overriding user edits.
pub(crate) fn resolve_probed_slot(
    current_slot: ClientSecretSlot,
    slot_dirty: bool,
    has_shared_default_secret: bool,
) -> ClientSecretSlot {
    if slot_dirty {
        current_slot
    } else if has_shared_default_secret {
        ClientSecretSlot::PerAccount
    } else {
        ClientSecretSlot::SharedDefault
    }
}

fn check_shared_default_secret(paths: &AppPaths) -> SharedDefaultSecretProbe {
    let cfg = match load_or_init_empty(&paths.config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            return SharedDefaultSecretProbe {
                existing_accounts: Vec::new(),
                shared_default: Err(format!("Could not read config.toml: {err}")),
            };
        }
    };
    let existing_accounts = cfg.configured_google_accounts();
    let shared_default = select_token_store(cfg.security.token_store, &paths.data_dir)
        .and_then(|store| store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT))
        .map(|creds| creds.is_some())
        .map_err(|err| err.to_string());
    SharedDefaultSecretProbe {
        existing_accounts,
        shared_default,
    }
}

struct AddAccountDialogBody {
    palette: TaskTwinePalette,
    mono_font: SharedString,
    supports_apple: bool,
    provider: AddAccountProvider,
    existing_accounts: Vec<String>,
    shared_default_state: SharedDefaultSecretState,
    secret_path: Option<PathBuf>,
    secret_slot: ClientSecretSlot,
    slot_dirty: bool,
    start_oauth: bool,
    submitting: bool,
    error: Option<String>,
    label_input: Entity<InputState>,
    slot_select: Entity<SelectState<SearchableVec<SlotItem>>>,
    _subscriptions: Vec<Subscription>,
    _probe_task: Option<Task<()>>,
    _picker_task: Option<Task<()>>,
}

impl AddAccountDialogBody {
    #[allow(clippy::too_many_arguments)]
    fn new(
        palette: TaskTwinePalette,
        mono_font: SharedString,
        paths: AppPaths,
        runtime: AppRuntime,
        supports_apple: bool,
        existing_accounts: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("personal, work, … ([a-z0-9_-]{1,64})")
        });
        let slot_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(slot_items("")),
                Some(gpui_kit::component::IndexPath::default()),
                window,
                cx,
            )
        });
        slot_select.update(cx, |select, cx| {
            select.set_selected_value(&ClientSecretSlot::SharedDefault, window, cx);
        });

        let label_sub = cx.subscribe_in(&label_input, window, |this, input, event, window, cx| {
            if matches!(event, InputEvent::Change) {
                let current_label = input.read(cx).value().to_string();
                let current_slot = this.secret_slot;
                this.slot_select.update(cx, |select, cx| {
                    select.set_items(SearchableVec::new(slot_items(&current_label)), window, cx);
                    select.set_selected_value(&current_slot, window, cx);
                });
                this.error = None;
                cx.notify();
            }
        });
        let slot_sub = cx.subscribe(&slot_select, |this, _, event, cx| {
            if let SelectEvent::Confirm(Some(slot)) = event {
                this.secret_slot = *slot;
                this.slot_dirty = true;
                this.error = None;
                cx.notify();
            }
        });

        let (rx, _handle) = runtime.spawn_blocking(move || check_shared_default_secret(&paths));
        let probe_task = cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |body, window, cx| {
                let assume_present = match outcome {
                    Ok(probe) => {
                        if !probe.existing_accounts.is_empty() {
                            body.existing_accounts = probe.existing_accounts;
                        }
                        let assume_present = probe.shared_default.as_ref().copied().unwrap_or(true);
                        body.shared_default_state =
                            SharedDefaultSecretState::from_probe_result(probe.shared_default);
                        assume_present
                    }
                    Err(_) => {
                        body.shared_default_state = SharedDefaultSecretState::Error(
                            "Credential check task terminated unexpectedly.".to_string(),
                        );
                        true
                    }
                };
                body.secret_slot =
                    resolve_probed_slot(body.secret_slot, body.slot_dirty, assume_present);
                let label = body.label_input.read(cx).value().to_string();
                let slot = body.secret_slot;
                body.slot_select.update(cx, |select, cx| {
                    select.set_items(SearchableVec::new(slot_items(&label)), window, cx);
                    select.set_selected_value(&slot, window, cx);
                });
                cx.notify();
            });
        });

        Self {
            palette,
            mono_font,
            supports_apple,
            provider: AddAccountProvider::Google,
            existing_accounts,
            shared_default_state: SharedDefaultSecretState::Checking,
            secret_path: None,
            secret_slot: ClientSecretSlot::SharedDefault,
            slot_dirty: false,
            start_oauth: true,
            submitting: false,
            error: None,
            label_input,
            slot_select,
            _subscriptions: vec![label_sub, slot_sub],
            _probe_task: Some(probe_task),
            _picker_task: None,
        }
    }

    fn draft(&self, cx: &App) -> AddAccountDraft {
        AddAccountDraft {
            provider: self.provider,
            label: self.label_input.read(cx).value().to_string(),
            existing_accounts: self.existing_accounts.clone(),
            has_shared_default_secret: matches!(
                self.shared_default_state,
                SharedDefaultSecretState::Present
            ),
            secret_path: self.secret_path.clone(),
            secret_slot: self.secret_slot,
            start_oauth: self.start_oauth,
        }
    }

    fn pick_secret_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select client_secret.json".into()),
        });
        self._picker_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |body, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            body.secret_path = Some(path);
                            body.error = None;
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => {
                        body.error = Some(format!("Failed to open file picker: {err}"));
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        }));
    }
}

impl Render for AddAccountDialogBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = self.mono_font.clone();
        let file_label = self.secret_path.as_ref().map(|p| {
            p.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        });
        let overwrite_warning =
            if self.provider == AddAccountProvider::Google && self.secret_path.is_some() {
                shared_default_overwrite_warning(&self.shared_default_state, self.secret_slot)
            } else {
                None
            };
        let (credential_status_text, credential_status_color) = match &self.shared_default_state {
            SharedDefaultSecretState::Checking => (
                "Checking for existing shared default credentials…".to_string(),
                palette.text_muted_color(),
            ),
            SharedDefaultSecretState::Present => (
                "Shared default credentials found. You can reuse them or import a separate client_secret.json.".to_string(),
                palette.text_muted_color(),
            ),
            SharedDefaultSecretState::Absent => (
                "No shared default credentials found. Import a Google OAuth client_secret.json file.".to_string(),
                palette.text_muted_color(),
            ),
            SharedDefaultSecretState::Error(err) => (
                format!("Could not check shared default credentials: {err}. Import a client_secret.json file to continue."),
                palette.status_warn_color(),
            ),
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(field_label(palette, "Provider"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.))
                            .child(
                                Button::new("add-acct-provider-google")
                                    .when(self.provider == AddAccountProvider::Google, |btn| {
                                        btn.primary()
                                    })
                                    .when(self.provider != AddAccountProvider::Google, |btn| {
                                        btn.outline()
                                    })
                                    .xsmall()
                                    .label("Google Tasks")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.provider = AddAccountProvider::Google;
                                        this.error = None;
                                        cx.notify();
                                    })),
                            )
                            .when(self.supports_apple, |this| {
                                this.child(
                                    Button::new("add-acct-provider-apple")
                                        .when(self.provider == AddAccountProvider::Apple, |btn| {
                                            btn.primary()
                                        })
                                        .when(self.provider != AddAccountProvider::Apple, |btn| {
                                            btn.outline()
                                        })
                                        .xsmall()
                                        .label("Apple Reminders")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.provider = AddAccountProvider::Apple;
                                            this.error = None;
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
            )
            .when(self.provider == AddAccountProvider::Google, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .child(field_label(palette, "Account label"))
                                .child(Input::new(&self.label_input).small())
                                .child(
                                    div()
                                        .font_family(mono_font.clone())
                                        .text_size(px(11.))
                                        .text_color(palette.text_subtle_color())
                                        .child("Lowercase ASCII [a-z0-9_-]{1,64}"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(field_label(palette, "OAuth client credentials"))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(credential_status_color)
                                        .child(credential_status_text),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            Button::new("add-acct-pick-secret")
                                                .outline()
                                                .xsmall()
                                                .icon(IconName::FolderOpen)
                                                .label("Choose client_secret.json…")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.pick_secret_file(window, cx);
                                                })),
                                        )
                                        .when_some(file_label, |row, name| {
                                            row.child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .font_family(mono_font.clone())
                                                    .text_size(px(11.5))
                                                    .text_color(palette.text_color())
                                                    .child(name),
                                            )
                                            .child(
                                                Button::new("add-acct-clear-secret")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Clear")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.secret_path = None;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                )
                                .when(self.secret_path.is_some(), |col| {
                                    col.child(
                                        div()
                                            .pt(px(4.))
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.))
                                            .child(field_label(palette, "Credential storage slot"))
                                            .child(Select::new(&self.slot_select).small())
                                            .when_some(overwrite_warning, |warn_col, warning| {
                                                warn_col.child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(palette.status_warn_color())
                                                        .child(warning),
                                                )
                                            }),
                                    )
                                }),
                        )
                        .child(
                            Checkbox::new("add-acct-start-oauth")
                                .checked(self.start_oauth)
                                .label("Start OAuth sign-in in browser after adding")
                                .on_click(cx.listener(|this, checked, _, cx| {
                                    this.start_oauth = *checked;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(self.provider == AddAccountProvider::Apple, |this| {
                this.child(
                    div()
                        .p(px(12.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(palette.border_color())
                        .bg(palette.surface_color().opacity(0.6))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(palette.text_color())
                                .child("Connect Apple Reminders"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.text_muted_color())
                                .child(
                                    "Request access to macOS Reminders and load available lists. If access was previously denied, you can open System Settings from the notification or Apple inspector.",
                                ),
                        ),
                )
            })
            .when_some(self.error.clone(), |this, err| {
                this.child(inline_error(palette, err))
            })
    }
}

/// Opens the Add Account modal dialog.
pub fn open_add_account_dialog(
    view: &mut WorkspaceView,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let paths = view.state.paths.clone();
    let runtime = view.runtime.clone();
    let supports_apple = view.state.capabilities.supports_apple_reminders;
    let existing_accounts = view
        .state
        .snapshot
        .as_ref()
        .map(|s| {
            s.google_accounts
                .iter()
                .map(|entry| entry.account.clone())
                .collect()
        })
        .unwrap_or_default();

    let body = cx.new(|cx| {
        AddAccountDialogBody::new(
            palette,
            mono_font,
            paths.clone(),
            runtime.clone(),
            supports_apple,
            existing_accounts,
            window,
            cx,
        )
    });
    let initial_focus = Cell::new(true);
    let dialog_id_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
    let dialog_closed: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    let view_weak = cx.entity().downgrade();
    let body_submit = body.clone();
    let dialog_id_for_ok = dialog_id_slot.clone();
    let dialog_closed_for_ok = dialog_closed.clone();
    let on_ok: DialogSubmitFn = Rc::new(move |_, window, cx| {
        let submitting = body_submit.read(cx).submitting;
        if submitting {
            return false;
        }
        let draft = body_submit.read(cx).draft(cx);
        if let Err(err) = validate_add_account_draft(&draft) {
            body_submit.update(cx, |state, cx| {
                state.error = Some(err);
                cx.notify();
            });
            return false;
        }

        body_submit.update(cx, |state, cx| {
            state.submitting = true;
            state.error = None;
            cx.notify();
        });

        let dialog_id_done = dialog_id_for_ok.clone();
        let dialog_closed_done = dialog_closed_for_ok.clone();
        let view_weak = view_weak.clone();
        let paths = paths.clone();
        let runtime = runtime.clone();

        match draft.provider {
            AddAccountProvider::Google => {
                let label = draft.label.trim().to_string();
                let secret_path = draft.secret_path.clone();
                let (per_account, shared) = match (&secret_path, draft.secret_slot) {
                    (Some(_), ClientSecretSlot::PerAccount) => (true, false),
                    (Some(_), ClientSecretSlot::SharedDefault) => (false, true),
                    (None, _) => (false, false),
                };
                let start_oauth = draft.start_oauth;
                let label_task = label.clone();
                let (rx, _handle) = runtime.spawn_blocking(move || {
                    add_google_account(
                        &paths,
                        &label_task,
                        secret_path.as_deref(),
                        per_account,
                        shared,
                    )
                });
                let body_done = body_submit.downgrade();
                window
                    .spawn(cx, async move |cx| {
                        let outcome = rx.recv().await;
                        let _ = cx.update(|window, cx| match outcome {
                            Ok(Ok(added)) => {
                                let cancelled =
                                    dialog_closed_done.get() || body_done.upgrade().is_none();
                                let _ = body_done.update(cx, |state, cx| {
                                    state.submitting = false;
                                    cx.notify();
                                });
                                if !cancelled {
                                    close_dialog_by_slot(&dialog_id_done, window, cx);
                                }
                                let msg = match added.imported_secret {
                                    Some(info) => format!(
                                        "Added google:{} (credentials saved to '{}' slot).",
                                        added.account, info.slot
                                    ),
                                    None => format!("Added google:{}.", added.account),
                                };
                                if let Some(view) = view_weak.upgrade() {
                                    view.update(cx, |ws, cx| {
                                        ws.notify_config_changed(msg, window, cx);
                                        ws.request_full_refresh(cx);
                                        if cancelled {
                                            if start_oauth {
                                                window.push_notification(
                                                    Notification::info(format!(
                                                        "google:{} was added after closing the dialog. Click Sign in when ready.",
                                                        added.account
                                                    )),
                                                    cx,
                                                );
                                            }
                                            return;
                                        }
                                        ws.open_route(
                                            Route::GoogleAccount {
                                                account: added.account.clone(),
                                            },
                                            cx,
                                        );
                                        if start_oauth {
                                            ws.start_google_oauth(
                                                added.account.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }
                            }
                            Ok(Err(err)) => {
                                let detail = err.to_string();
                                let updated = body_done
                                    .update(cx, |state, cx| {
                                        state.submitting = false;
                                        state.error = Some(detail.clone());
                                        cx.notify();
                                    })
                                    .is_ok();
                                if !updated {
                                    window.push_notification(
                                        Notification::error(format!(
                                            "Failed to add Google account: {detail}"
                                        )),
                                        cx,
                                    );
                                }
                            }
                            Err(_) => {
                                let detail = "Add account task terminated unexpectedly.";
                                let updated = body_done
                                    .update(cx, |state, cx| {
                                        state.submitting = false;
                                        state.error = Some(detail.to_string());
                                        cx.notify();
                                    })
                                    .is_ok();
                                if !updated {
                                    window.push_notification(Notification::error(detail), cx);
                                }
                            }
                        });
                    })
                    .detach();
            }
            AddAccountProvider::Apple => {
                let (rx, _handle) = runtime.spawn_future(async move {
                    let config = load_or_init_empty(&paths.config_path).ok();
                    let (subtasks, snooze) = config
                        .map(|cfg| {
                            (
                                cfg.providers.apple.subtasks_sqlite,
                                cfg.sync.snooze_sync_mode,
                            )
                        })
                        .unwrap_or((SubtasksSqliteMode::default(), SnoozeSyncMode::default()));
                    let lists = match platform::build_local_provider(subtasks, snooze) {
                        Some(local) => local.as_task_provider().list_containers().await,
                        None => Err(tasktwine_core::error::TaskTwineError::Internal(
                            "Apple Reminders is unavailable on this platform".to_string(),
                        )),
                    };
                    let access = platform::reminders_access_state();
                    (lists, access)
                });
                let body_done = body_submit.downgrade();
                window
                    .spawn(cx, async move |cx| {
                        let outcome = rx.recv().await;
                        let _ = cx.update(|window, cx| match outcome {
                            Ok((Ok(lists), _access)) => {
                                let cancelled =
                                    dialog_closed_done.get() || body_done.upgrade().is_none();
                                let _ = body_done.update(cx, |state, cx| {
                                    state.submitting = false;
                                    cx.notify();
                                });
                                if !cancelled {
                                    close_dialog_by_slot(&dialog_id_done, window, cx);
                                }
                                let count = lists.len();
                                if let Some(view) = view_weak.upgrade() {
                                    view.update(cx, |ws, cx| {
                                        ws.apple_remote_lists = RemoteListsState::Loaded(lists);
                                        if !cancelled {
                                            ws.open_route(Route::AppleAccount, cx);
                                        }
                                        ws.request_full_refresh(cx);
                                        window.push_notification(
                                            Notification::success(format!(
                                                "Apple Reminders connected ({count} list{} loaded).",
                                                if count == 1 { "" } else { "s" }
                                            )),
                                            cx,
                                        );
                                    });
                                }
                            }
                            Ok((Err(err), access)) => {
                                let detail = err.to_string();
                                let updated = body_done
                                    .update(cx, |state, cx| {
                                        state.submitting = false;
                                        state.error = Some(detail.clone());
                                        cx.notify();
                                    })
                                    .is_ok();
                                let denied = matches!(
                                    access,
                                    RemindersAccessState::Denied
                                        | RemindersAccessState::Restricted
                                        | RemindersAccessState::WriteOnly
                                );
                                if denied {
                                    window.push_notification(
                                        Notification::warning(
                                            "Apple Reminders access is denied. Open System Settings to grant access.",
                                        )
                                        .action(|_, _, cx| {
                                            let note = cx.entity().downgrade();
                                            Button::new("toast-open-reminders")
                                                .outline()
                                                .xsmall()
                                                .label("Open Reminders Settings")
                                                .on_click(move |_, window, cx| {
                                                    let _ = note.update(cx, |n, cx| {
                                                        n.dismiss(window, cx);
                                                    });
                                                    let _ = platform::open_permission_settings(
                                                        PermissionTarget::Reminders,
                                                    );
                                                })
                                        }),
                                        cx,
                                    );
                                } else if !updated {
                                    window.push_notification(
                                        Notification::error(format!(
                                            "Failed to connect Apple Reminders: {detail}"
                                        )),
                                        cx,
                                    );
                                }
                            }
                            Err(_) => {
                                let detail = "Apple Reminders access check terminated unexpectedly.";
                                let updated = body_done
                                    .update(cx, |state, cx| {
                                        state.submitting = false;
                                        state.error = Some(detail.to_string());
                                        cx.notify();
                                    })
                                    .is_ok();
                                if !updated {
                                    window.push_notification(Notification::error(detail), cx);
                                }
                            }
                        });
                    })
                    .detach();
            }
        }
        false
    });

    let closed_for_cancel = dialog_closed.clone();
    let footer = cx.new(|cx| {
        ModalFooter::new(
            body.clone(),
            dialog_id_slot.clone(),
            "add-acct-cancel",
            "add-acct-confirm",
            ButtonVariant::Primary,
            |state| {
                let label = match (state.provider, state.submitting) {
                    (AddAccountProvider::Google, false) => "Add Google account",
                    (AddAccountProvider::Google, true) => "Adding…",
                    (AddAccountProvider::Apple, false) => "Connect Apple Reminders",
                    (AddAccountProvider::Apple, true) => "Connecting…",
                };
                (SharedString::from(label), state.submitting)
            },
            on_ok.clone(),
            Some(Rc::new(move || closed_for_cancel.set(true))),
            cx,
        )
    });

    let body_for_render = body.clone();
    let footer_for_render = footer.clone();
    let closed_for_dialog = dialog_closed;

    let dialog_id = window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            body_for_render
                .read(cx)
                .label_input
                .focus_handle(cx)
                .focus(window, cx);
        }

        let on_ok = on_ok.clone();
        let closed_for_dialog = closed_for_dialog.clone();
        dialog
            .width(px(480.))
            .overlay_closable(false)
            .title("Add account")
            .child(body_for_render.clone())
            .footer(footer_for_render.clone())
            .on_close(move |_, _, _| closed_for_dialog.set(true))
            .on_ok(move |ev, window, cx| on_ok(ev, window, cx))
    });
    dialog_id_slot.set(Some(dialog_id));
}

struct ImportSecretDialogBody {
    palette: TaskTwinePalette,
    mono_font: SharedString,
    account: String,
    shared_default_state: SharedDefaultSecretState,
    secret_path: Option<PathBuf>,
    secret_slot: ClientSecretSlot,
    submitting: bool,
    error: Option<String>,
    slot_select: Entity<SelectState<SearchableVec<SlotItem>>>,
    _subscription: Subscription,
    _probe_task: Option<Task<()>>,
    _picker_task: Option<Task<()>>,
}

impl ImportSecretDialogBody {
    #[allow(clippy::too_many_arguments)]
    fn new(
        palette: TaskTwinePalette,
        mono_font: SharedString,
        paths: AppPaths,
        runtime: AppRuntime,
        account: String,
        has_shared_default_secret: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_slot =
            if has_shared_default_secret == Some(true) || account != DEFAULT_GOOGLE_ACCOUNT {
                ClientSecretSlot::PerAccount
            } else {
                ClientSecretSlot::SharedDefault
            };
        let slot_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(slot_items(&account)),
                Some(gpui_kit::component::IndexPath::default()),
                window,
                cx,
            )
        });
        slot_select.update(cx, |select, cx| {
            select.set_selected_value(&initial_slot, window, cx);
        });
        let sub = cx.subscribe(&slot_select, |this, _, event, cx| {
            if let SelectEvent::Confirm(Some(slot)) = event {
                this.secret_slot = *slot;
                this.error = None;
                cx.notify();
            }
        });

        let initial_state = match has_shared_default_secret {
            Some(true) => SharedDefaultSecretState::Present,
            Some(false) => SharedDefaultSecretState::Absent,
            None => SharedDefaultSecretState::Checking,
        };
        let probe_task = if has_shared_default_secret.is_none() {
            let (rx, _handle) = runtime.spawn_blocking(move || check_shared_default_secret(&paths));
            Some(cx.spawn(async move |this, cx| {
                let outcome = rx.recv().await;
                let _ = this.update(cx, |body, cx| {
                    body.shared_default_state = match outcome {
                        Ok(probe) => {
                            SharedDefaultSecretState::from_probe_result(probe.shared_default)
                        }
                        Err(_) => SharedDefaultSecretState::Error(
                            "Credential check task terminated unexpectedly.".to_string(),
                        ),
                    };
                    cx.notify();
                });
            }))
        } else {
            None
        };

        Self {
            palette,
            mono_font,
            account,
            shared_default_state: initial_state,
            secret_path: None,
            secret_slot: initial_slot,
            submitting: false,
            error: None,
            slot_select,
            _subscription: sub,
            _probe_task: probe_task,
            _picker_task: None,
        }
    }

    fn pick_secret_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select client_secret.json".into()),
        });
        self._picker_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            let _ = this.update(cx, |body, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            body.secret_path = Some(path);
                            body.error = None;
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => {
                        body.error = Some(format!("Failed to open file picker: {err}"));
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        }));
    }
}

impl Render for ImportSecretDialogBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = self.mono_font.clone();
        let file_label = self.secret_path.as_ref().map(|p| {
            p.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string())
        });
        let overwrite_warning =
            shared_default_overwrite_warning(&self.shared_default_state, self.secret_slot);
        let probe_error = match &self.shared_default_state {
            SharedDefaultSecretState::Error(err) => Some(format!(
                "Could not check shared default credentials: {err}."
            )),
            _ => None,
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(palette.text_muted_color())
                    .child(format!(
                        "Import a Google OAuth client_secret.json file for google:{}. Secret contents are never displayed.",
                        self.account
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("import-secret-pick-file")
                            .outline()
                            .xsmall()
                            .icon(IconName::FolderOpen)
                            .label("Choose client_secret.json…")
                            .disabled(self.submitting)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pick_secret_file(window, cx);
                            })),
                    )
                    .when_some(file_label, |row, name| {
                        row.child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(mono_font.clone())
                                .text_size(px(11.5))
                                .text_color(palette.text_color())
                                .child(name),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(field_label(palette, "Credential storage slot"))
                    .child(Select::new(&self.slot_select).small())
                    .when_some(overwrite_warning, |col, warning| {
                        col.child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.status_warn_color())
                                .child(warning),
                        )
                    })
                    .when_some(probe_error, |col, message| {
                        col.child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.status_warn_color())
                                .child(message),
                        )
                    }),
            )
            .when_some(self.error.clone(), |this, err| {
                this.child(inline_error(palette, err))
            })
    }
}

/// Opens the dialog for importing or updating `client_secret.json` for an existing Google account.
pub fn open_import_client_secret_dialog(
    view: &mut WorkspaceView,
    account: &str,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let paths = view.state.paths.clone();
    let runtime = view.runtime.clone();
    let has_shared_default_secret = view
        .google_account_details
        .get(account)
        .map(|d| d.has_shared_default_secret);
    let account_owned = account.to_string();

    let body = cx.new(|cx| {
        ImportSecretDialogBody::new(
            palette,
            mono_font,
            paths.clone(),
            runtime.clone(),
            account_owned.clone(),
            has_shared_default_secret,
            window,
            cx,
        )
    });
    let dialog_id_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
    let view_weak = cx.entity().downgrade();
    let body_submit = body.clone();
    let dialog_id_for_ok = dialog_id_slot.clone();
    let on_ok: DialogSubmitFn = Rc::new(move |_, window, cx| {
        let (submitting, secret_path, secret_slot, account) = {
            let state = body_submit.read(cx);
            (
                state.submitting,
                state.secret_path.clone(),
                state.secret_slot,
                state.account.clone(),
            )
        };
        if submitting {
            return false;
        }
        let Some(path) = secret_path else {
            body_submit.update(cx, |state, cx| {
                state.error = Some("Choose a client_secret.json file first.".to_string());
                cx.notify();
            });
            return false;
        };
        body_submit.update(cx, |state, cx| {
            state.submitting = true;
            state.error = None;
            cx.notify();
        });
        let (per_account, force_shared) = match secret_slot {
            ClientSecretSlot::PerAccount => (true, false),
            ClientSecretSlot::SharedDefault => (false, true),
        };
        let dialog_id_done = dialog_id_for_ok.clone();
        let account_task = account.clone();
        let paths_task = paths.clone();
        let view_weak = view_weak.clone();
        let (rx, _handle) = runtime.spawn_blocking(move || {
            update_google_client_secret(
                &paths_task,
                &account_task,
                &path,
                per_account,
                force_shared,
            )
        });
        let body_done = body_submit.downgrade();
        window
            .spawn(cx, async move |cx| {
                let outcome = rx.recv().await;
                let _ = cx.update(|window, cx| match outcome {
                    Ok(Ok(info)) => {
                        let _ = body_done.update(cx, |state, cx| {
                            state.submitting = false;
                            cx.notify();
                        });
                        close_dialog_by_slot(&dialog_id_done, window, cx);
                        if let Some(view) = view_weak.upgrade() {
                            view.update(cx, |ws, cx| {
                                ws.notify_config_changed(
                                    format!(
                                        "Imported client credentials into '{}' slot.",
                                        info.slot
                                    ),
                                    window,
                                    cx,
                                );
                                ws.reload_google_account_details(account.clone(), cx);
                                ws.request_full_refresh(cx);
                            });
                        }
                    }
                    Ok(Err(err)) => {
                        let detail = err.to_string();
                        let updated = body_done
                            .update(cx, |state, cx| {
                                state.submitting = false;
                                state.error = Some(detail.clone());
                                cx.notify();
                            })
                            .is_ok();
                        if !updated {
                            window.push_notification(
                                Notification::error(format!(
                                    "Failed to import client credentials: {detail}"
                                )),
                                cx,
                            );
                        }
                    }
                    Err(_) => {
                        let detail = "Credential import task terminated unexpectedly.";
                        let updated = body_done
                            .update(cx, |state, cx| {
                                state.submitting = false;
                                state.error = Some(detail.to_string());
                                cx.notify();
                            })
                            .is_ok();
                        if !updated {
                            window.push_notification(Notification::error(detail), cx);
                        }
                    }
                });
            })
            .detach();
        false
    });
    let footer = cx.new(|cx| {
        ModalFooter::new(
            body.clone(),
            dialog_id_slot.clone(),
            "import-secret-cancel",
            "import-secret-confirm",
            ButtonVariant::Primary,
            |state| {
                let label = if state.submitting {
                    "Importing…"
                } else {
                    "Import"
                };
                (SharedString::from(label), state.submitting)
            },
            on_ok.clone(),
            None,
            cx,
        )
    });
    let body_for_render = body.clone();
    let footer_for_render = footer.clone();
    let account_title = account_owned;

    let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
        let on_ok = on_ok.clone();
        dialog
            .width(px(460.))
            .overlay_closable(false)
            .title(format!(
                "Import client_secret.json · google:{account_title}"
            ))
            .child(body_for_render.clone())
            .footer(footer_for_render.clone())
            .on_ok(move |ev, window, cx| on_ok(ev, window, cx))
    });
    dialog_id_slot.set(Some(dialog_id));
}

fn field_label(palette: TaskTwinePalette, text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(11.5))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(palette.text_color())
        .child(text)
}

fn inline_error(palette: TaskTwinePalette, message: String) -> impl IntoElement {
    div()
        .w_full()
        .p(px(9.))
        .rounded(px(6.))
        .border_1()
        .border_color(palette.status_err_color().opacity(0.35))
        .bg(palette.status_err_bg_color())
        .flex()
        .flex_row()
        .items_start()
        .gap(px(6.))
        .child(
            Icon::new(IconName::CircleAlert)
                .size(px(13.))
                .text_color(palette.status_err_color()),
        )
        .child(
            div()
                .flex_1()
                .text_size(px(12.))
                .text_color(palette.status_err_color())
                .child(message),
        )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        AddAccountDraft, AddAccountProvider, ClientSecretSlot, SharedDefaultSecretState,
        resolve_probed_slot, shared_default_overwrite_warning, validate_add_account_draft,
    };

    fn google_draft(label: &str) -> AddAccountDraft {
        AddAccountDraft {
            provider: AddAccountProvider::Google,
            label: label.to_string(),
            existing_accounts: vec!["existing".to_string()],
            has_shared_default_secret: false,
            secret_path: Some(PathBuf::from("/tmp/client_secret.json")),
            secret_slot: ClientSecretSlot::SharedDefault,
            start_oauth: true,
        }
    }

    #[test]
    fn validate_add_account_draft_checks_label_and_secret_requirement() {
        assert!(validate_add_account_draft(&google_draft("personal")).is_ok());
        assert!(validate_add_account_draft(&google_draft("")).is_err());
        assert!(validate_add_account_draft(&google_draft("Invalid Name")).is_err());
        assert!(validate_add_account_draft(&google_draft("existing")).is_err());
        let too_long = "a".repeat(65);
        assert!(validate_add_account_draft(&google_draft(&too_long)).is_err());

        let mut missing_secret = google_draft("work");
        missing_secret.secret_path = None;
        missing_secret.has_shared_default_secret = false;
        assert!(validate_add_account_draft(&missing_secret).is_err());

        let mut empty_secret_path = google_draft("work");
        empty_secret_path.secret_path = Some(PathBuf::new());
        empty_secret_path.has_shared_default_secret = false;
        assert!(validate_add_account_draft(&empty_secret_path).is_err());

        let mut reuses_shared = google_draft("work");
        reuses_shared.secret_path = None;
        reuses_shared.has_shared_default_secret = true;
        assert!(validate_add_account_draft(&reuses_shared).is_ok());

        let apple = AddAccountDraft {
            provider: AddAccountProvider::Apple,
            label: String::new(),
            existing_accounts: Vec::new(),
            has_shared_default_secret: false,
            secret_path: None,
            secret_slot: ClientSecretSlot::SharedDefault,
            start_oauth: false,
        };
        assert!(validate_add_account_draft(&apple).is_ok());
    }

    #[test]
    fn shared_default_overwrite_warning_covers_checking_present_absent_and_error_states() {
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Checking,
                ClientSecretSlot::PerAccount
            )
            .is_none()
        );
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Present,
                ClientSecretSlot::PerAccount
            )
            .is_none()
        );
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Absent,
                ClientSecretSlot::SharedDefault
            )
            .is_none()
        );
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Present,
                ClientSecretSlot::SharedDefault
            )
            .is_some_and(|msg| msg.contains("replaces existing"))
        );
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Checking,
                ClientSecretSlot::SharedDefault
            )
            .is_some_and(|msg| msg.contains("checking"))
        );
        assert!(
            shared_default_overwrite_warning(
                &SharedDefaultSecretState::Error("keychain locked".to_string()),
                ClientSecretSlot::SharedDefault
            )
            .is_some_and(|msg| msg.contains("may replace") && !msg.contains("checking"))
        );
    }

    #[test]
    fn check_shared_default_secret_surfaces_config_read_error() {
        let root = std::env::temp_dir().join(format!(
            "tasktwine-gui-secret-probe-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let config_path = root.join("config.toml");
        std::fs::write(&config_path, "not valid toml [[[").unwrap();
        let data_dir = root.join("data");
        let paths = tasktwine_service::paths::AppPaths {
            config_path,
            state_db_path: data_dir.join("state.sqlite3"),
            log_dir: root.join("logs"),
            sync_lock_path: data_dir.join("sync.lock"),
            data_dir,
        };
        let probe = super::check_shared_default_secret(&paths);
        assert!(probe.shared_default.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_probed_slot_preserves_user_selection_when_dirty() {
        assert_eq!(
            resolve_probed_slot(ClientSecretSlot::SharedDefault, false, true),
            ClientSecretSlot::PerAccount
        );
        assert_eq!(
            resolve_probed_slot(ClientSecretSlot::PerAccount, false, false),
            ClientSecretSlot::SharedDefault
        );
        assert_eq!(
            resolve_probed_slot(ClientSecretSlot::SharedDefault, true, true),
            ClientSecretSlot::SharedDefault
        );
        assert_eq!(
            resolve_probed_slot(ClientSecretSlot::PerAccount, true, false),
            ClientSecretSlot::PerAccount
        );
    }
}
