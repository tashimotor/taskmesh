//! Structured Settings editor for `[sync]`, `[security]`, and platform-gated `[providers.apple]`.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::config::{
    AppConfig, AppleConfig, ConflictPolicy, DeletePolicy, SecurityConfig, SnoozeSyncMode,
    SubtasksSqliteMode, SyncConfig, TokenStoreKind,
};
use tasktwine_service::platform;

use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::workspace::WorkspaceView;

/// Select option wrapper for [`ConflictPolicy`].
#[derive(Debug, Clone)]
pub struct ConflictPolicyOption {
    pub label: SharedString,
    pub value: ConflictPolicy,
}

impl SelectItem for ConflictPolicyOption {
    type Value = ConflictPolicy;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Select option wrapper for [`DeletePolicy`].
#[derive(Debug, Clone)]
pub struct DeletePolicyOption {
    pub label: SharedString,
    pub value: DeletePolicy,
}

impl SelectItem for DeletePolicyOption {
    type Value = DeletePolicy;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Select option wrapper for [`SnoozeSyncMode`].
#[derive(Debug, Clone)]
pub struct SnoozeSyncOption {
    pub label: SharedString,
    pub value: SnoozeSyncMode,
}

impl SelectItem for SnoozeSyncOption {
    type Value = SnoozeSyncMode;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Select option wrapper for [`TokenStoreKind`].
#[derive(Debug, Clone)]
pub struct TokenStoreOption {
    pub label: SharedString,
    pub value: TokenStoreKind,
}

impl SelectItem for TokenStoreOption {
    type Value = TokenStoreKind;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Select option wrapper for [`SubtasksSqliteMode`].
#[derive(Debug, Clone)]
pub struct SubtasksModeOption {
    pub label: SharedString,
    pub value: SubtasksSqliteMode,
}

impl SelectItem for SubtasksModeOption {
    type Value = SubtasksSqliteMode;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

pub fn conflict_policy_options() -> Vec<ConflictPolicyOption> {
    vec![
        ConflictPolicyOption {
            label: "newest_wins".into(),
            value: ConflictPolicy::NewestWins,
        },
        ConflictPolicyOption {
            label: "google_wins".into(),
            value: ConflictPolicy::GoogleWins,
        },
        ConflictPolicyOption {
            label: "apple_wins".into(),
            value: ConflictPolicy::AppleWins,
        },
    ]
}

pub fn delete_policy_options() -> Vec<DeletePolicyOption> {
    vec![
        DeletePolicyOption {
            label: "two_way".into(),
            value: DeletePolicy::TwoWay,
        },
        DeletePolicyOption {
            label: "no_delete".into(),
            value: DeletePolicy::NoDelete,
        },
        DeletePolicyOption {
            label: "google_to_apple".into(),
            value: DeletePolicy::GoogleToApple,
        },
        DeletePolicyOption {
            label: "apple_to_google".into(),
            value: DeletePolicy::AppleToGoogle,
        },
    ]
}

pub fn snooze_sync_options() -> Vec<SnoozeSyncOption> {
    vec![
        SnoozeSyncOption {
            label: "reschedule".into(),
            value: SnoozeSyncMode::Reschedule,
        },
        SnoozeSyncOption {
            label: "local_only".into(),
            value: SnoozeSyncMode::LocalOnly,
        },
    ]
}

pub fn token_store_options(
    supports_system_secret_store: bool,
    system_secret_store_name: &str,
) -> Vec<TokenStoreOption> {
    let mut items = Vec::new();
    if supports_system_secret_store {
        items.push(TokenStoreOption {
            label: SharedString::from(format!("keychain ({system_secret_store_name})")),
            value: TokenStoreKind::Keychain,
        });
    }
    items.push(TokenStoreOption {
        label: "file (local data/secrets dir)".into(),
        value: TokenStoreKind::File,
    });
    items
}

pub fn subtasks_mode_options() -> Vec<SubtasksModeOption> {
    vec![
        SubtasksModeOption {
            label: "auto".into(),
            value: SubtasksSqliteMode::Auto,
        },
        SubtasksModeOption {
            label: "off".into(),
            value: SubtasksSqliteMode::Off,
        },
        SubtasksModeOption {
            label: "required".into(),
            value: SubtasksSqliteMode::Required,
        },
    ]
}

/// Tracks whether the Settings form controls hold values loaded from a valid `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsSyncState {
    pub loaded_from_valid_config: bool,
    pub validation_error: Option<String>,
    pub saving: bool,
}

impl SettingsSyncState {
    /// Reconciles Settings form validity after a snapshot refresh.
    ///
    /// Missing or invalid configurations force the editor back to read-only and clear stale load
    /// or validation errors. When a missing or invalid file later recovers while controls remain
    /// unloaded, stale load errors are cleared while saving stays disabled until
    /// [`Self::mark_loaded`] runs after a successful disk read.
    pub fn on_snapshot(&mut self, config_exists: bool, has_config_error: bool) {
        if !config_exists || has_config_error {
            self.loaded_from_valid_config = false;
            self.validation_error = None;
        } else if !self.loaded_from_valid_config {
            self.validation_error = None;
        }
    }

    /// Marks the form controls as synchronized with a valid on-disk `config.toml`.
    pub fn mark_loaded(&mut self) {
        self.loaded_from_valid_config = true;
        self.validation_error = None;
    }

    /// Marks the form controls as unloaded after a missing or failed `config.toml` read.
    pub fn mark_load_failed(&mut self, error: Option<String>) {
        self.loaded_from_valid_config = false;
        self.validation_error = error;
    }

    /// Returns `true` when editor controls and `Save` must remain disabled.
    pub fn is_read_only(
        &self,
        snapshot_loaded: bool,
        config_exists: bool,
        has_config_error: bool,
    ) -> bool {
        !snapshot_loaded
            || !config_exists
            || has_config_error
            || !self.loaded_from_valid_config
            || self.saving
    }

    /// Returns `true` when `config.toml` exists and is valid, yet form controls have not loaded it.
    pub fn needs_reload(
        &self,
        snapshot_loaded: bool,
        config_exists: bool,
        has_config_error: bool,
    ) -> bool {
        snapshot_loaded && config_exists && !has_config_error && !self.loaded_from_valid_config
    }
}

/// Editable string-backed draft mirroring `[sync]`, `[security]`, and `[providers.apple]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDraft {
    pub poll_interval_secs: String,
    pub full_sync_interval_hours: String,
    pub debounce_ms: String,
    pub conflict_policy: ConflictPolicy,
    pub delete_policy: DeletePolicy,
    pub max_deletes_per_cycle: String,
    pub max_delete_ratio: String,
    pub snooze_sync_mode: SnoozeSyncMode,
    pub token_store: TokenStoreKind,
    pub subtasks_sqlite: SubtasksSqliteMode,
}

impl SettingsDraft {
    /// Builds an editable draft from a validated [`AppConfig`].
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            poll_interval_secs: config.sync.poll_interval_secs.to_string(),
            full_sync_interval_hours: config.sync.full_sync_interval_hours.to_string(),
            debounce_ms: config.sync.debounce_ms.to_string(),
            conflict_policy: config.sync.conflict_policy,
            delete_policy: config.sync.delete_policy,
            max_deletes_per_cycle: config.sync.max_deletes_per_cycle.to_string(),
            max_delete_ratio: config.sync.max_delete_ratio.to_string(),
            snooze_sync_mode: config.sync.snooze_sync_mode,
            token_store: config.security.token_store,
            subtasks_sqlite: config.providers.apple.subtasks_sqlite,
        }
    }
}

impl Default for SettingsDraft {
    fn default() -> Self {
        Self::from_config(&AppConfig::empty())
    }
}

fn parse_u64_field(field: &str, raw: &str, min: u64) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("sync.{field} must not be empty"));
    }
    let value = trimmed
        .parse::<u64>()
        .map_err(|_| format!("sync.{field} must be a non-negative integer, got '{trimmed}'"))?;
    if value < min {
        return Err(format!("sync.{field} must be >= {min}, got {value}"));
    }
    Ok(value)
}

fn parse_usize_field(field: &str, raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("sync.{field} must not be empty"));
    }
    trimmed
        .parse::<usize>()
        .map_err(|_| format!("sync.{field} must be a non-negative integer, got '{trimmed}'"))
}

fn parse_ratio_field(raw: &str) -> Result<f64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("sync.max_delete_ratio must not be empty".to_string());
    }
    let value = trimmed.parse::<f64>().map_err(|_| {
        format!("sync.max_delete_ratio must be a number in (0.0, 1.0], got '{trimmed}'")
    })?;
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(format!(
            "sync.max_delete_ratio must be a finite number in (0.0, 1.0], got '{trimmed}'"
        ));
    }
    Ok(value)
}

/// Parses and validates all numeric and ratio inputs before constructing `SyncConfig` or calling
/// `tasktwine_service::manage::save_settings`.
pub fn parse_and_validate_settings_draft(
    draft: &SettingsDraft,
) -> Result<(SyncConfig, SecurityConfig, AppleConfig), String> {
    let poll_interval_secs = parse_u64_field("poll_interval_secs", &draft.poll_interval_secs, 1)?;
    let full_sync_interval_hours = parse_u64_field(
        "full_sync_interval_hours",
        &draft.full_sync_interval_hours,
        0,
    )?;
    let debounce_ms = parse_u64_field("debounce_ms", &draft.debounce_ms, 0)?;
    let max_deletes_per_cycle =
        parse_usize_field("max_deletes_per_cycle", &draft.max_deletes_per_cycle)?;
    let max_delete_ratio = parse_ratio_field(&draft.max_delete_ratio)?;

    let sync = SyncConfig {
        poll_interval_secs,
        full_sync_interval_hours,
        debounce_ms,
        conflict_policy: draft.conflict_policy,
        delete_policy: draft.delete_policy,
        max_deletes_per_cycle,
        max_delete_ratio,
        snooze_sync_mode: draft.snooze_sync_mode,
    };
    let security = SecurityConfig {
        token_store: draft.token_store,
    };
    let apple = AppleConfig {
        subtasks_sqlite: draft.subtasks_sqlite,
    };

    let mut check = AppConfig::empty();
    check.sync = sync.clone();
    check.security = security.clone();
    check.providers.apple = apple.clone();
    check.validate().map_err(|err| err.to_string())?;

    Ok((sync, security, apple))
}

/// Renders the structured Settings editor, preserving corrupt `config.toml` files read-only.
pub fn render_settings_view(view: &WorkspaceView, cx: &mut Context<WorkspaceView>) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let caps = view.state.capabilities;
    let snapshot = view.state.snapshot.as_ref();

    let snapshot_loaded = snapshot.is_some();
    let config_exists = snapshot.is_some_and(|snap| snap.config_exists);
    let config_error = snapshot.and_then(|snap| snap.config_error.clone());
    let is_corrupt = config_error.is_some();
    let is_missing = snapshot_loaded && !config_exists;
    let needs_reload =
        view.settings_sync_state
            .needs_reload(snapshot_loaded, config_exists, is_corrupt);
    let read_only =
        view.settings_sync_state
            .is_read_only(snapshot_loaded, config_exists, is_corrupt);
    let reset_disabled =
        !snapshot_loaded || is_missing || is_corrupt || view.settings_sync_state.saving;
    let config_path = snapshot
        .map(|snap| snap.config_path.clone())
        .unwrap_or_else(|| view.state.paths.config_path.clone());
    let state_db_path = snapshot
        .map(|snap| snap.state_db_path.clone())
        .unwrap_or_else(|| view.state.paths.state_db_path.clone());
    let log_dir_path = view.state.paths.log_dir.clone();

    let unsupported_secret_configured = !caps.supports_system_secret_store
        && snapshot
            .and_then(|snap| snap.token_store_kind)
            .is_some_and(|kind| kind == TokenStoreKind::Keychain);

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(palette.elevated_surface_color())
        .child(
            div()
                .w_full()
                .px(px(20.))
                .py(px(14.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.45))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child("Settings"),
                        )
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(config_path.display().to_string()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .when(view.settings_sync_state.saving, |this| {
                            this.child(Spinner::new().small())
                        })
                        .child(
                            Button::new("settings-reset-btn")
                                .outline()
                                .small()
                                .disabled(reset_disabled)
                                .label(if needs_reload { "Reload" } else { "Reset" })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.load_settings_from_disk(window, cx);
                                })),
                        )
                        .child(
                            Button::new("settings-save-btn")
                                .primary()
                                .small()
                                .disabled(read_only)
                                .label(if view.settings_sync_state.saving {
                                    "Saving…"
                                } else {
                                    "Save"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_settings_from_ui(window, cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .id("settings-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(20.))
                .py(px(16.))
                .flex()
                .flex_col()
                .gap(px(14.))
                .when_some(config_error, |this, err| {
                    let reveal_path = config_path.clone();
                    this.child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .p(px(14.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(palette.status_err_color().opacity(0.4))
                            .bg(palette.status_err_bg_color())
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        Icon::new(IconName::TriangleAlert)
                                            .size(px(14.))
                                            .text_color(palette.status_err_color()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(palette.status_err_color())
                                            .child("config.toml is invalid — read-only mode"),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(mono_font.clone())
                                    .text_size(px(11.5))
                                    .text_color(palette.text_color())
                                    .child(err),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_muted_color())
                                    .child(
                                        "TaskTwine will not overwrite this file while it cannot be parsed. Fix the syntax error and click Reload.",
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        Button::new("settings-corrupt-reveal")
                                            .outline()
                                            .xsmall()
                                            .icon(IconName::FolderOpen)
                                            .label("Reveal config.toml")
                                            .on_click(cx.listener(move |_, _, window, cx| {
                                                if let Err(err) =
                                                    platform::reveal_in_file_manager(&reveal_path)
                                                {
                                                    window.push_notification(
                                                        Notification::error(format!(
                                                            "Could not reveal config.toml: {err}"
                                                        )),
                                                        cx,
                                                    );
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("settings-corrupt-reload")
                                            .outline()
                                            .xsmall()
                                            .label("Reload")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.load_settings_from_disk(window, cx);
                                                this.request_full_refresh(cx);
                                            })),
                                    ),
                            ),
                    )
                })
                .when(is_missing, |this| {
                    this.child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .p(px(14.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(palette.border_variant_color())
                            .bg(palette.surface_color().opacity(0.6))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_muted_color())
                                    .child(
                                        "No config.toml exists yet. Complete the Setup Wizard to initialize your workspace before editing settings.",
                                    ),
                            )
                            .child(
                                Button::new("settings-open-onboarding")
                                    .primary()
                                    .xsmall()
                                    .label("Open Setup Wizard")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_route_with_window(Route::Onboarding, window, cx);
                                    })),
                            ),
                    )
                })
                .when(needs_reload, |this| {
                    this.child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .p(px(14.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(palette.status_warn_color().opacity(0.4))
                            .bg(palette.status_warn_bg_color())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_color())
                                    .child(
                                        "config.toml is now available and valid. Reload settings from disk before editing so current values are not overwritten.",
                                    ),
                            )
                            .child(
                                Button::new("settings-needs-reload-btn")
                                    .primary()
                                    .xsmall()
                                    .label("Reload")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.load_settings_from_disk(window, cx);
                                    })),
                            ),
                    )
                })
                .when_some(
                    view.settings_sync_state
                        .validation_error
                        .clone()
                        .filter(|_| !is_corrupt),
                    |this, err| {
                    this.child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .px(px(12.))
                            .py(px(9.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(palette.status_err_color().opacity(0.4))
                            .bg(palette.status_err_bg_color())
                            .text_size(px(12.))
                            .text_color(palette.status_err_color())
                            .child(err),
                    )
                })
                .child(render_section_card(
                    palette,
                    mono_font.clone(),
                    "[sync]",
                    "Polling intervals, conflict resolution, and mass-delete safety thresholds.",
                    vec![
                        field_row(
                            palette,
                            mono_font.clone(),
                            "poll_interval_secs",
                            "Seconds between background polling runs (>= 1).",
                            Input::new(&view.settings_poll_input)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "full_sync_interval_hours",
                            "Hours between full reconcile passes (0 disables periodic full sync).",
                            Input::new(&view.settings_full_sync_input)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "debounce_ms",
                            "Delay in milliseconds before syncing after a local store change.",
                            Input::new(&view.settings_debounce_input)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "conflict_policy",
                            "Resolution strategy when both sides change between cycles.",
                            Select::new(&view.settings_conflict_select)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "delete_policy",
                            "Controls whether deletions propagate bidirectionally or one way.",
                            Select::new(&view.settings_delete_select)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "max_deletes_per_cycle",
                            "Absolute delete count guard per sync cycle.",
                            Input::new(&view.settings_max_deletes_input)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "max_delete_ratio",
                            "Fraction of tasks in (0.0, 1.0] allowed to delete per cycle.",
                            Input::new(&view.settings_max_ratio_input)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                        field_row(
                            palette,
                            mono_font.clone(),
                            "snooze_sync_mode",
                            "Whether reminder snoozes reschedule Google Tasks or stay local.",
                            Select::new(&view.settings_snooze_select)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        ),
                    ],
                ))
                .child(render_section_card(
                    palette,
                    mono_font.clone(),
                    "[security]",
                    if caps.supports_system_secret_store {
                        "Choose where OAuth tokens and client credentials are stored."
                    } else {
                        "System secret store is unavailable on this platform; using file storage."
                    },
                    vec![field_row(
                        palette,
                        mono_font.clone(),
                        "token_store",
                        if unsupported_secret_configured {
                            "Config currently requests 'keychain', which is unavailable here. Switch to 'file' and save."
                        } else if caps.supports_system_secret_store {
                            "Switching stores requires re-importing secrets or signing in again."
                        } else {
                            "File token store writes credentials under the local data/secrets directory."
                        },
                        Select::new(&view.settings_token_store_select)
                            .small()
                            .disabled(read_only)
                            .into_any_element(),
                    )],
                ))
                .when(caps.supports_apple_reminders, |this| {
                    this.child(render_section_card(
                        palette,
                        mono_font.clone(),
                        "[providers.apple]",
                        "Local Apple Reminders hierarchy and subtask discovery settings.",
                        vec![field_row(
                            palette,
                            mono_font.clone(),
                            "subtasks_sqlite",
                            "Read Reminders SQLite stores to preserve subtasks (requires Full Disk Access).",
                            Select::new(&view.settings_subtasks_select)
                                .small()
                                .disabled(read_only)
                                .into_any_element(),
                        )],
                    ))
                })
                .child(render_paths_card(
                    palette,
                    mono_font,
                    caps.file_manager_name,
                    config_path,
                    state_db_path,
                    log_dir_path,
                    cx,
                )),
        )
        .into_any_element()
}

fn render_section_card(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    title: &'static str,
    description: &'static str,
    rows: Vec<AnyElement>,
) -> impl IntoElement {
    div()
        .w_full()
        .max_w(px(760.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.5))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.text_color())
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_subtle_color())
                        .child(description),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(12.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .children(rows),
        )
}

fn field_row(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    key: &'static str,
    hint: &'static str,
    control: AnyElement,
) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .font_family(mono_font)
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(palette.text_color())
                        .child(key),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(palette.text_subtle_color())
                        .child(hint),
                ),
        )
        .child(div().w(px(240.)).flex_shrink_0().child(control))
        .into_any_element()
}

fn render_paths_card(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    file_manager_name: &str,
    config_path: PathBuf,
    state_db_path: PathBuf,
    log_dir_path: PathBuf,
    cx: &mut Context<WorkspaceView>,
) -> impl IntoElement {
    let entries = [
        ("settings-reveal-config", "config.toml", config_path),
        ("settings-reveal-db", "state.sqlite3", state_db_path),
        ("settings-reveal-logs", "Logs folder", log_dir_path),
    ];

    div()
        .w_full()
        .max_w(px(760.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.elevated_surface_color())
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(8.))
                .border_b_1()
                .border_color(palette.border_color())
                .bg(palette.surface_color().opacity(0.5))
                .font_family(mono_font.clone())
                .text_size(px(11.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(palette.text_subtle_color())
                .child("LOCAL PATHS"),
        )
        .children(
            entries
                .into_iter()
                .enumerate()
                .map(|(idx, (id, label, path))| {
                    let reveal_path = path.clone();
                    let reveal_label = format!("Reveal in {file_manager_name}");
                    div()
                        .w_full()
                        .px(px(14.))
                        .py(px(9.))
                        .when(idx < 2, |this| {
                            this.border_b_1().border_color(palette.border_color())
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(palette.text_color())
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(mono_font.clone())
                                        .text_size(px(11.5))
                                        .text_color(palette.text_muted_color())
                                        .child(path.display().to_string()),
                                ),
                        )
                        .child(
                            Button::new(id)
                                .outline()
                                .xsmall()
                                .icon(IconName::FolderOpen)
                                .label(reveal_label)
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    if !reveal_path.exists() {
                                        window.push_notification(
                                            Notification::warning(format!(
                                                "Path does not exist yet: {}",
                                                reveal_path.display()
                                            )),
                                            cx,
                                        );
                                        return;
                                    }
                                    if let Err(err) = platform::reveal_in_file_manager(&reveal_path)
                                    {
                                        window.push_notification(
                                            Notification::error(format!(
                                                "Could not reveal path: {err}"
                                            )),
                                            cx,
                                        );
                                    }
                                })),
                        )
                }),
        )
}

#[cfg(test)]
mod tests {
    use tasktwine_core::config::{
        ConflictPolicy, DeletePolicy, SnoozeSyncMode, SubtasksSqliteMode, TokenStoreKind,
    };

    use super::{SettingsDraft, SettingsSyncState, parse_and_validate_settings_draft};

    fn valid_draft() -> SettingsDraft {
        SettingsDraft {
            poll_interval_secs: "180".to_string(),
            full_sync_interval_hours: "6".to_string(),
            debounce_ms: "1500".to_string(),
            conflict_policy: ConflictPolicy::NewestWins,
            delete_policy: DeletePolicy::TwoWay,
            max_deletes_per_cycle: "20".to_string(),
            max_delete_ratio: "0.30".to_string(),
            snooze_sync_mode: SnoozeSyncMode::Reschedule,
            token_store: TokenStoreKind::Keychain,
            subtasks_sqlite: SubtasksSqliteMode::Auto,
        }
    }

    #[test]
    fn settings_draft_rejects_invalid_numeric_and_ratio_inputs() {
        for bad_ratio in [
            "", " ", "0", "0.0", "-0.1", "1.2", "abc", "NaN", "nan", "inf", "-inf",
        ] {
            let mut draft = valid_draft();
            draft.max_delete_ratio = bad_ratio.to_string();
            let err = parse_and_validate_settings_draft(&draft)
                .expect_err(&format!("expected ratio '{bad_ratio}' to be rejected"));
            assert!(
                err.contains("max_delete_ratio"),
                "expected max_delete_ratio error for '{bad_ratio}', got: {err}"
            );
        }

        for bad_poll in ["", "0", "-1", "abc", "1.5"] {
            let mut draft = valid_draft();
            draft.poll_interval_secs = bad_poll.to_string();
            let err = parse_and_validate_settings_draft(&draft)
                .expect_err(&format!("expected poll '{bad_poll}' to be rejected"));
            assert!(
                err.contains("poll_interval_secs"),
                "expected poll_interval_secs error for '{bad_poll}', got: {err}"
            );
        }

        for bad_full in ["", "-1", "abc", "2.5"] {
            let mut draft = valid_draft();
            draft.full_sync_interval_hours = bad_full.to_string();
            let err = parse_and_validate_settings_draft(&draft)
                .expect_err(&format!("expected full sync '{bad_full}' to be rejected"));
            assert!(
                err.contains("full_sync_interval_hours"),
                "expected full_sync_interval_hours error for '{bad_full}', got: {err}"
            );
        }

        for bad_debounce in ["", "-50", "abc", "10.5"] {
            let mut draft = valid_draft();
            draft.debounce_ms = bad_debounce.to_string();
            let err = parse_and_validate_settings_draft(&draft).expect_err(&format!(
                "expected debounce '{bad_debounce}' to be rejected"
            ));
            assert!(
                err.contains("debounce_ms"),
                "expected debounce_ms error for '{bad_debounce}', got: {err}"
            );
        }

        for bad_max_deletes in ["", "-1", "abc", "3.2"] {
            let mut draft = valid_draft();
            draft.max_deletes_per_cycle = bad_max_deletes.to_string();
            let err = parse_and_validate_settings_draft(&draft).expect_err(&format!(
                "expected max_deletes_per_cycle '{bad_max_deletes}' to be rejected"
            ));
            assert!(
                err.contains("max_deletes_per_cycle"),
                "expected max_deletes_per_cycle error for '{bad_max_deletes}', got: {err}"
            );
        }

        let mut ok_draft = valid_draft();
        ok_draft.poll_interval_secs = " 120 ".to_string();
        ok_draft.full_sync_interval_hours = "0".to_string();
        ok_draft.debounce_ms = "0".to_string();
        ok_draft.max_deletes_per_cycle = "0".to_string();
        ok_draft.max_delete_ratio = "1.0".to_string();
        let (sync, security, apple) =
            parse_and_validate_settings_draft(&ok_draft).expect("valid boundary draft must pass");
        assert_eq!(sync.poll_interval_secs, 120);
        assert_eq!(sync.full_sync_interval_hours, 0);
        assert_eq!(sync.debounce_ms, 0);
        assert_eq!(sync.max_deletes_per_cycle, 0);
        assert!((sync.max_delete_ratio - 1.0).abs() < f64::EPSILON);
        assert_eq!(security.token_store, TokenStoreKind::Keychain);
        assert_eq!(apple.subtasks_sqlite, SubtasksSqliteMode::Auto);
    }

    #[test]
    fn settings_sync_state_gates_saving_across_corrupt_and_missing_recovery() {
        let mut state = SettingsSyncState::default();
        assert!(!state.loaded_from_valid_config);
        assert!(state.is_read_only(true, true, true));
        assert!(!state.needs_reload(true, true, true));

        // Corrupt reload records a load error while keeping the form read-only.
        state.mark_load_failed(Some("config.toml is invalid: bad syntax".to_string()));
        assert!(!state.loaded_from_valid_config);
        assert!(state.is_read_only(true, true, true));

        // External fix flips snapshot to valid: stale error clears, yet saving stays blocked
        // until `mark_loaded` confirms controls were reloaded from disk.
        state.on_snapshot(true, false);
        assert_eq!(state.validation_error, None);
        assert!(!state.loaded_from_valid_config);
        assert!(state.needs_reload(true, true, false));
        assert!(state.is_read_only(true, true, false));

        // Successful reload enables editing and saving.
        state.mark_loaded();
        assert!(state.loaded_from_valid_config);
        assert!(!state.needs_reload(true, true, false));
        assert!(!state.is_read_only(true, true, false));

        // Inline save validation errors survive valid snapshot refreshes.
        state.validation_error = Some("sync.poll_interval_secs must be >= 1".to_string());
        state.on_snapshot(true, false);
        assert_eq!(
            state.validation_error.as_deref(),
            Some("sync.poll_interval_secs must be >= 1")
        );
        assert!(!state.is_read_only(true, true, false));

        // Active save keeps controls disabled.
        state.saving = true;
        assert!(state.is_read_only(true, true, false));
        state.saving = false;

        // Disappearing or newly corrupt file resets loaded flag and clears stale error.
        state.on_snapshot(false, false);
        assert!(!state.loaded_from_valid_config);
        assert_eq!(state.validation_error, None);
        assert!(state.is_read_only(true, false, false));
        assert!(!state.needs_reload(true, false, false));

        // Recreating the file requires an explicit reload before saving is allowed again.
        state.on_snapshot(true, false);
        assert!(!state.loaded_from_valid_config);
        assert!(state.needs_reload(true, true, false));
        assert!(state.is_read_only(true, true, false));

        state.mark_loaded();
        state.on_snapshot(true, true);
        assert!(!state.loaded_from_valid_config);
        assert_eq!(state.validation_error, None);
        assert!(state.is_read_only(true, true, true));
    }
}
