//! Account inspector views for Google Tasks accounts and Apple Reminders.

use chrono::{DateTime, Utc};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::config::{DEFAULT_GOOGLE_ACCOUNT, SubtasksSqliteMode};
use tasktwine_core::model::RemoteList;
use tasktwine_service::dashboard::{GoogleAccountSnapshot, LinkSnapshot};
use tasktwine_service::manage::{
    describe_client_credentials_status, load_config, select_token_store,
};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{PermissionTarget, RemindersAccessState, SubtasksProbeState};

use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::workspace::{StatusTone, WorkspaceView, google_account_status_meta};

/// Non-secret client credential slot status displayed in the Google account inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleCredentialSlotStatus {
    StoredPerAccount,
    StoredSharedDefault,
    Fallback,
    Missing,
    Error(String),
}

impl GoogleCredentialSlotStatus {
    pub fn label(&self) -> (&'static str, StatusTone) {
        match self {
            Self::StoredPerAccount => ("Stored (per-account)", StatusTone::Ok),
            Self::StoredSharedDefault => ("Stored (shared default)", StatusTone::Ok),
            Self::Fallback => ("Environment / fallback", StatusTone::Ok),
            Self::Missing => ("Missing", StatusTone::Warn),
            Self::Error(_) => ("Error", StatusTone::Err),
        }
    }
}

/// Non-secret metadata loaded on demand for a configured Google account profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleAccountDetails {
    pub account: String,
    pub credentials_status: GoogleCredentialSlotStatus,
    pub has_shared_default_secret: bool,
    pub has_token: bool,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub token_has_refresh: bool,
    pub token_expired_without_refresh: bool,
    pub token_error: Option<String>,
    pub effective_endpoint: String,
    pub is_endpoint_override: bool,
}

/// Async loading state for remote task lists or Reminders lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RemoteListsState {
    #[default]
    Idle,
    Loading,
    Loaded(Vec<RemoteList>),
    Error(String),
}

/// Loads non-secret credential, token expiry, and endpoint metadata for `account`.
pub fn load_google_account_details(paths: &AppPaths, account: &str) -> GoogleAccountDetails {
    let now = Utc::now();
    let config = match load_config(&paths.config_path) {
        Ok(config) => config,
        Err(err) => {
            return GoogleAccountDetails {
                account: account.to_string(),
                credentials_status: GoogleCredentialSlotStatus::Error(err.to_string()),
                has_shared_default_secret: false,
                has_token: false,
                token_expires_at: None,
                token_has_refresh: false,
                token_expired_without_refresh: false,
                token_error: Some(err.to_string()),
                effective_endpoint: "—".to_string(),
                is_endpoint_override: false,
            };
        }
    };

    let effective = config.providers.google.effective_account(account);
    let is_endpoint_override = config
        .providers
        .google
        .accounts
        .get(account)
        .and_then(|profile| profile.endpoint.as_ref())
        .is_some();

    let token_store = match select_token_store(config.security.token_store, &paths.data_dir) {
        Ok(store) => store,
        Err(err) => {
            let message = err.to_string();
            return GoogleAccountDetails {
                account: account.to_string(),
                credentials_status: GoogleCredentialSlotStatus::Error(message.clone()),
                has_shared_default_secret: false,
                has_token: false,
                token_expires_at: None,
                token_has_refresh: false,
                token_expired_without_refresh: false,
                token_error: Some(message),
                effective_endpoint: effective.endpoint,
                is_endpoint_override,
            };
        }
    };

    let (has_shared_default_secret, credentials_status) =
        resolve_google_credential_status(&config, token_store.as_ref(), account);

    let (
        has_token,
        token_expires_at,
        token_has_refresh,
        token_expired_without_refresh,
        token_error,
    ) = match token_store.load_token(account) {
        Ok(Some(token)) => {
            let has_refresh = token.refresh_token.is_some();
            let expires_at = token.expires_at;
            let expired_without_refresh = expires_at.is_some_and(|exp| exp <= now) && !has_refresh;
            (true, expires_at, has_refresh, expired_without_refresh, None)
        }
        Ok(None) => (false, None, false, false, None),
        Err(err) => (false, None, false, false, Some(err.to_string())),
    };

    GoogleAccountDetails {
        account: account.to_string(),
        credentials_status,
        has_shared_default_secret,
        has_token,
        token_expires_at,
        token_has_refresh,
        token_expired_without_refresh,
        token_error,
        effective_endpoint: effective.endpoint,
        is_endpoint_override,
    }
}

struct EmptyTokenStore;

impl tasktwine_core::auth::TokenStore for EmptyTokenStore {
    fn load_token(
        &self,
        _account: &str,
    ) -> tasktwine_core::error::Result<Option<tasktwine_core::auth::OAuthToken>> {
        Ok(None)
    }

    fn save_token(
        &self,
        _account: &str,
        _token: &tasktwine_core::auth::OAuthToken,
    ) -> tasktwine_core::error::Result<()> {
        Ok(())
    }

    fn delete_token(&self, _account: &str) -> tasktwine_core::error::Result<()> {
        Ok(())
    }

    fn load_client_credentials(
        &self,
        _account: &str,
    ) -> tasktwine_core::error::Result<Option<tasktwine_core::auth::OAuthClientCredentials>> {
        Ok(None)
    }

    fn save_client_credentials(
        &self,
        _account: &str,
        _creds: &tasktwine_core::auth::OAuthClientCredentials,
    ) -> tasktwine_core::error::Result<()> {
        Ok(())
    }

    fn delete_client_credentials(&self, _account: &str) -> tasktwine_core::error::Result<()> {
        Ok(())
    }
}

/// Reads each Keychain/file credential slot at most once and delegates fallback resolution
/// to `describe_client_credentials_status` with an empty store to avoid redundant reads.
fn resolve_google_credential_status(
    config: &tasktwine_core::config::AppConfig,
    token_store: &dyn tasktwine_core::auth::TokenStore,
    account: &str,
) -> (bool, GoogleCredentialSlotStatus) {
    let default_result = token_store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT);
    let has_shared_default_secret = matches!(default_result, Ok(Some(_)));

    if account == DEFAULT_GOOGLE_ACCOUNT {
        let status = match default_result {
            Ok(Some(_)) => GoogleCredentialSlotStatus::StoredSharedDefault,
            Ok(None) => match describe_client_credentials_status(config, &EmptyTokenStore, account)
            {
                Ok(label) if label == "present (fallback)" => GoogleCredentialSlotStatus::Fallback,
                Ok(_) => GoogleCredentialSlotStatus::Missing,
                Err(err) => GoogleCredentialSlotStatus::Error(err.to_string()),
            },
            Err(err) => GoogleCredentialSlotStatus::Error(err.to_string()),
        };
        return (has_shared_default_secret, status);
    }

    let status = match token_store.load_client_credentials(account) {
        Ok(Some(_)) => GoogleCredentialSlotStatus::StoredPerAccount,
        Err(err) => GoogleCredentialSlotStatus::Error(err.to_string()),
        Ok(None) => match default_result {
            Ok(Some(_)) => GoogleCredentialSlotStatus::StoredSharedDefault,
            Err(err) => GoogleCredentialSlotStatus::Error(err.to_string()),
            Ok(None) => match describe_client_credentials_status(config, &EmptyTokenStore, account)
            {
                Ok(label) if label == "present (fallback)" => GoogleCredentialSlotStatus::Fallback,
                Ok(_) => GoogleCredentialSlotStatus::Missing,
                Err(err) => GoogleCredentialSlotStatus::Error(err.to_string()),
            },
        },
    };
    (has_shared_default_secret, status)
}

/// Formats the Subtasks SQLite probe status directly without reusing EventKit authorization state.
pub fn format_subtasks_probe_state(probe: Option<&SubtasksProbeState>) -> (String, Option<String>) {
    match probe {
        None => ("Not probed".to_string(), None),
        Some(SubtasksProbeState::Available { readable_dbs }) => {
            (format!("Available ({readable_dbs} db)"), None)
        }
        Some(SubtasksProbeState::PermissionDenied { path, detail }) => (
            "Permission denied (Full Disk Access)".to_string(),
            Some(format!("{detail} ({})", path.display())),
        ),
        Some(SubtasksProbeState::Unavailable { detail }) => {
            ("Unavailable".to_string(), Some(detail.clone()))
        }
        Some(SubtasksProbeState::Unsupported) => ("Unsupported".to_string(), None),
    }
}

fn subtasks_probe_tone(probe: Option<&SubtasksProbeState>) -> StatusTone {
    match probe {
        Some(SubtasksProbeState::Available { .. }) => StatusTone::Ok,
        Some(SubtasksProbeState::PermissionDenied { .. }) => StatusTone::Warn,
        Some(SubtasksProbeState::Unavailable { .. }) => StatusTone::Warn,
        Some(SubtasksProbeState::Unsupported) | None => StatusTone::Subtle,
    }
}

fn format_reminders_access(state: RemindersAccessState) -> (String, StatusTone) {
    match state {
        RemindersAccessState::FullAccess => ("Full access".to_string(), StatusTone::Ok),
        RemindersAccessState::Denied => ("Denied".to_string(), StatusTone::Warn),
        RemindersAccessState::Restricted => ("Restricted".to_string(), StatusTone::Warn),
        RemindersAccessState::WriteOnly => ("Write-only".to_string(), StatusTone::Warn),
        RemindersAccessState::NotDetermined => ("Not determined".to_string(), StatusTone::Subtle),
        RemindersAccessState::Unknown(code) => (format!("Unknown ({code})"), StatusTone::Warn),
        RemindersAccessState::Unsupported => ("Unsupported".to_string(), StatusTone::Subtle),
    }
}

fn format_expiry_delta(now: DateTime<Utc>, expires_at: DateTime<Utc>) -> String {
    let secs = expires_at.signed_duration_since(now).num_seconds();
    if secs >= 0 {
        if secs < 60 {
            "in <1m".to_string()
        } else if secs < 3600 {
            format!("in {}m", secs / 60)
        } else if secs < 86_400 {
            format!("in {}h", secs / 3600)
        } else {
            format!("in {}d", secs / 86_400)
        }
    } else {
        let elapsed = secs.unsigned_abs();
        if elapsed < 60 {
            "expired just now".to_string()
        } else if elapsed < 3600 {
            format!("expired {}m ago", elapsed / 60)
        } else if elapsed < 86_400 {
            format!("expired {}h ago", elapsed / 3600)
        } else {
            format!("expired {}d ago", elapsed / 86_400)
        }
    }
}

fn format_subtasks_mode(mode: Option<SubtasksSqliteMode>) -> &'static str {
    match mode {
        Some(SubtasksSqliteMode::Auto) => "auto",
        Some(SubtasksSqliteMode::Off) => "off",
        Some(SubtasksSqliteMode::Required) => "required",
        None => "—",
    }
}

/// Renders the Google Tasks account inspector view.
pub fn render_google_account_view(
    view: &WorkspaceView,
    account: &str,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let snapshot = view.state.snapshot.as_ref();
    let acct_snapshot: Option<&GoogleAccountSnapshot> = snapshot.and_then(|s| {
        s.google_accounts
            .iter()
            .find(|entry| entry.account == account)
    });
    let details = view.google_account_details.get(account);
    let lists_state = view
        .google_remote_lists
        .get(account)
        .cloned()
        .unwrap_or_default();
    let lists_loading = matches!(lists_state, RemoteListsState::Loading);

    let (badge_label, badge_tone) = match acct_snapshot {
        Some(entry) => google_account_status_meta(entry),
        None => ("unknown".to_string(), StatusTone::Subtle),
    };

    let has_token = details
        .map(|d| d.has_token)
        .or_else(|| acct_snapshot.map(|s| s.has_token))
        .unwrap_or(false);
    let oauth_pending_here = view
        .state
        .oauth_pending
        .as_ref()
        .filter(|pending| pending.account == account);
    let oauth_pending_other = view
        .state
        .oauth_pending
        .as_ref()
        .filter(|pending| pending.account != account);
    let oauth_busy = view.state.oauth_pending.is_some();

    let linked_groups: Vec<LinkSnapshot> = snapshot
        .map(|s| {
            let prefix = format!("google:{account} [");
            s.links
                .iter()
                .filter(|link| link.endpoints.iter().any(|ep| ep.starts_with(&prefix)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let (cred_label, cred_tone, cred_detail) = match details {
        Some(d) => {
            let (label, tone) = d.credentials_status.label();
            let detail = match &d.credentials_status {
                GoogleCredentialSlotStatus::StoredPerAccount => {
                    "Dedicated OAuth client credentials stored for this account.".to_string()
                }
                GoogleCredentialSlotStatus::StoredSharedDefault => {
                    "Reusing shared 'default' OAuth client credentials.".to_string()
                }
                GoogleCredentialSlotStatus::Fallback => {
                    "Resolved from environment or fallback configuration.".to_string()
                }
                GoogleCredentialSlotStatus::Missing => {
                    "Import a client_secret.json file before signing in.".to_string()
                }
                GoogleCredentialSlotStatus::Error(err) => err.clone(),
            };
            (label, tone, detail)
        }
        None => match acct_snapshot {
            Some(s) if s.has_client_credentials => (
                "Present",
                StatusTone::Ok,
                "Client credentials are available (values are never displayed).".to_string(),
            ),
            Some(_) => (
                "Missing",
                StatusTone::Warn,
                "Import a client_secret.json file before signing in.".to_string(),
            ),
            None => (
                "Loading…",
                StatusTone::Subtle,
                "Checking credential slot…".to_string(),
            ),
        },
    };

    let (token_label, token_tone, refresh_text, expiry_text, token_error) = match details {
        Some(d) => {
            let (label, tone) = if d.token_error.is_some() {
                ("Error", StatusTone::Err)
            } else if !d.has_token {
                ("Missing", StatusTone::Warn)
            } else if d.token_expired_without_refresh {
                ("Expired (no refresh token)", StatusTone::Warn)
            } else {
                ("Authorized", StatusTone::Ok)
            };
            let refresh = if d.has_token {
                if d.token_has_refresh {
                    "Present"
                } else {
                    "Missing"
                }
            } else {
                "—"
            };
            let expiry = match (d.token_expires_at, snapshot) {
                (Some(ts), Some(snap)) => format!(
                    "{} ({})",
                    ts.format("%Y-%m-%d %H:%M UTC"),
                    format_expiry_delta(snap.now, ts)
                ),
                (Some(ts), None) => ts.format("%Y-%m-%d %H:%M UTC").to_string(),
                (None, _) => "—".to_string(),
            };
            (label, tone, refresh, expiry, d.token_error.clone())
        }
        None => match acct_snapshot {
            Some(s) if s.error.is_some() => (
                "Error",
                StatusTone::Err,
                "—",
                "—".to_string(),
                s.error.clone(),
            ),
            Some(s) if !s.has_token => ("Missing", StatusTone::Warn, "—", "—".to_string(), None),
            Some(s) if s.token_expired_without_refresh => (
                "Expired (no refresh token)",
                StatusTone::Warn,
                "Missing",
                "—".to_string(),
                None,
            ),
            Some(_) => ("Authorized", StatusTone::Ok, "—", "—".to_string(), None),
            None => ("Loading…", StatusTone::Subtle, "—", "—".to_string(), None),
        },
    };

    let endpoint_value = details
        .map(|d| d.effective_endpoint.clone())
        .unwrap_or_else(|| "Loading…".to_string());
    let endpoint_badge = details.map(|d| {
        if d.is_endpoint_override {
            "override"
        } else {
            "default"
        }
    });

    let oauth_account = account.to_string();
    let lists_account = account.to_string();
    let import_account = account.to_string();
    let logout_account = account.to_string();
    let remove_account = account.to_string();
    let lists_account_empty = account.to_string();

    div()
        .id("google-account-view")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(20.))
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(16.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child(format!("google:{account}")),
                        )
                        .child(status_pill(
                            palette,
                            mono_font.clone(),
                            badge_label,
                            badge_tone,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            Button::new("google-acct-sign-in")
                                .primary()
                                .xsmall()
                                .disabled(oauth_busy)
                                .label(if has_token { "Re-authorize" } else { "Sign in" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_google_oauth(oauth_account.clone(), window, cx);
                                })),
                        )
                        .child(
                            Button::new("google-acct-load-lists")
                                .outline()
                                .xsmall()
                                .disabled(lists_loading)
                                .label("Load remote lists")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.load_google_remote_lists(
                                        lists_account.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("google-acct-import-secret")
                                .outline()
                                .xsmall()
                                .label("Import client_secret.json")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_import_client_secret_dialog(
                                        import_account.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("google-acct-logout")
                                .outline()
                                .xsmall()
                                .disabled(!has_token)
                                .label("Log out")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_logout_google_account(
                                        logout_account.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("google-acct-remove")
                                .danger()
                                .outline()
                                .xsmall()
                                .label("Remove account")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_remove_google_account(
                                        remove_account.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
        .when_some(oauth_pending_here, |this, pending| {
            let has_url = pending.authorization_url.is_some();
            this.child(render_oauth_waiting_banner(
                palette,
                mono_font.clone(),
                &pending.account,
                has_url,
                cx,
            ))
        })
        .when_some(oauth_pending_other, |this, pending| {
            let target = pending.account.clone();
            this.child(
                div()
                    .w_full()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(palette.status_accent_color().opacity(0.35))
                    .bg(palette.status_accent_bg_color())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(Spinner::new().xsmall())
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_color())
                                    .child(format!(
                                        "OAuth sign-in is waiting for google:{}.",
                                        pending.account
                                    )),
                            ),
                    )
                    .child(
                        Button::new("google-oauth-view-active")
                            .outline()
                            .xsmall()
                            .label("Open")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_route(
                                    Route::GoogleAccount {
                                        account: target.clone(),
                                    },
                                    cx,
                                );
                            })),
                    ),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(12.))
                .child(inspector_card(
                    palette,
                    "Client credentials",
                    status_pill(
                        palette,
                        mono_font.clone(),
                        cred_label.to_string(),
                        cred_tone,
                    ),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(palette.text_muted_color())
                                .child(cred_detail),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.text_subtle_color())
                                .child("Secret values are redacted and never shown in the UI."),
                        ),
                ))
                .child(inspector_card(
                    palette,
                    "OAuth token",
                    status_pill(
                        palette,
                        mono_font.clone(),
                        token_label.to_string(),
                        token_tone,
                    ),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(meta_kv_row(
                            palette,
                            mono_font.clone(),
                            "Refresh token",
                            refresh_text.to_string(),
                        ))
                        .child(meta_kv_row(
                            palette,
                            mono_font.clone(),
                            "Expires",
                            expiry_text,
                        ))
                        .when_some(token_error, |this, err| {
                            this.child(
                                div()
                                    .pt(px(2.))
                                    .text_size(px(11.5))
                                    .text_color(palette.status_err_color())
                                    .child(err),
                            )
                        }),
                ))
                .child(inspector_card(
                    palette,
                    "API endpoint",
                    match endpoint_badge {
                        Some(badge) => status_pill(
                            palette,
                            mono_font.clone(),
                            badge.to_string(),
                            if badge == "override" {
                                StatusTone::Accent
                            } else {
                                StatusTone::Subtle
                            },
                        ),
                        None => div().into_any_element(),
                    },
                    div()
                        .font_family(mono_font.clone())
                        .text_size(px(11.5))
                        .text_color(palette.text_color())
                        .child(endpoint_value),
                ))
                .child(inspector_card(
                    palette,
                    "Linked sync groups",
                    status_pill(
                        palette,
                        mono_font.clone(),
                        format!("{}", linked_groups.len()),
                        StatusTone::Subtle,
                    ),
                    render_linked_groups_list(palette, mono_font.clone(), linked_groups, cx),
                )),
        )
        .child(render_remote_lists_card(
            palette,
            mono_font,
            "Remote Google Tasks lists",
            &lists_state,
            "Load remote lists to inspect accessible Google Tasks lists.",
            cx.listener(move |this, _, window, cx| {
                this.load_google_remote_lists(lists_account_empty.clone(), window, cx);
            }),
        ))
        .into_any_element()
}

/// Renders the Apple Reminders account inspector view when supported by the current OS.
pub fn render_apple_account_view(
    view: &WorkspaceView,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);

    if !view.state.capabilities.supports_apple_reminders {
        return div()
            .flex_1()
            .p(px(24.))
            .child(
                div()
                    .max_w(px(560.))
                    .p(px(18.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(palette.border_color())
                    .bg(palette.surface_color().opacity(0.45))
                    .text_size(px(13.))
                    .text_color(palette.text_muted_color())
                    .child("Apple Reminders is not supported on this platform."),
            )
            .into_any_element();
    }

    let snapshot = view.state.snapshot.as_ref();
    let (auth_label, auth_tone) = match snapshot {
        Some(s) => format_reminders_access(s.apple.reminders_auth),
        None => ("Loading…".to_string(), StatusTone::Subtle),
    };
    let (probe_label, probe_detail) = match snapshot {
        Some(s) => format_subtasks_probe_state(s.apple.subtasks_probe.as_ref()),
        None => ("Loading…".to_string(), None),
    };
    let probe_tone = snapshot
        .map(|s| subtasks_probe_tone(s.apple.subtasks_probe.as_ref()))
        .unwrap_or(StatusTone::Subtle);
    let sqlite_mode_label = format_subtasks_mode(snapshot.and_then(|s| s.subtasks_sqlite_mode));

    let linked_groups: Vec<LinkSnapshot> = snapshot
        .map(|s| {
            s.links
                .iter()
                .filter(|link| link.endpoints.iter().any(|ep| ep.starts_with("apple [")))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let lists_state = view.apple_remote_lists.clone();
    let lists_loading = matches!(lists_state, RemoteListsState::Loading);
    let supports_fda = view.state.capabilities.supports_full_disk_access;

    div()
        .id("apple-account-view")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(20.))
        .flex()
        .flex_col()
        .gap(px(16.))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .font_family(mono_font.clone())
                                .text_size(px(16.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child("apple:reminders"),
                        )
                        .child(status_pill(
                            palette,
                            mono_font.clone(),
                            auth_label.clone(),
                            auth_tone,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            Button::new("apple-acct-load-lists")
                                .primary()
                                .xsmall()
                                .disabled(lists_loading)
                                .label("Load lists / Request access")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.load_apple_remote_lists(window, cx);
                                })),
                        )
                        .child(
                            Button::new("apple-acct-open-reminders")
                                .outline()
                                .xsmall()
                                .label("Open Reminders Settings")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_permission_settings_action(
                                        PermissionTarget::Reminders,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .when(supports_fda, |this| {
                            this.child(
                                Button::new("apple-acct-open-fda")
                                    .outline()
                                    .xsmall()
                                    .label("Open Full Disk Access Settings")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_permission_settings_action(
                                            PermissionTarget::FullDiskAccess,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(
                            Button::new("apple-acct-reveal-app")
                                .outline()
                                .xsmall()
                                .label("Reveal TaskTwine.app")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reveal_app_bundle_action(window, cx);
                                })),
                        )
                        .child(
                            Button::new("apple-acct-reveal-cli")
                                .outline()
                                .xsmall()
                                .label("Reveal tasktwine CLI")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reveal_cli_binary_action(window, cx);
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(12.))
                .child(inspector_card(
                    palette,
                    "EventKit access",
                    status_pill(palette, mono_font.clone(), auth_label, auth_tone),
                    div()
                        .text_size(px(12.))
                        .text_color(palette.text_muted_color())
                        .child("Non-prompting authorization check from macOS EventKit."),
                ))
                .child(inspector_card(
                    palette,
                    "Subtasks SQLite",
                    status_pill(palette, mono_font.clone(), probe_label, probe_tone),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(meta_kv_row(
                            palette,
                            mono_font.clone(),
                            "Config mode",
                            sqlite_mode_label.to_string(),
                        ))
                        .when_some(probe_detail, |this, detail| {
                            this.child(
                                div()
                                    .pt(px(2.))
                                    .text_size(px(11.5))
                                    .text_color(palette.text_muted_color())
                                    .child(detail),
                            )
                        }),
                ))
                .child(inspector_card(
                    palette,
                    "Linked sync groups",
                    status_pill(
                        palette,
                        mono_font.clone(),
                        format!("{}", linked_groups.len()),
                        StatusTone::Subtle,
                    ),
                    render_linked_groups_list(palette, mono_font.clone(), linked_groups, cx),
                )),
        )
        .child(render_remote_lists_card(
            palette,
            mono_font,
            "Apple Reminders lists",
            &lists_state,
            "Load lists to request Reminders access (if needed) and inspect available lists.",
            cx.listener(|this, _, window, cx| {
                this.load_apple_remote_lists(window, cx);
            }),
        ))
        .into_any_element()
}

fn render_oauth_waiting_banner(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    account: &str,
    has_url: bool,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    div()
        .w_full()
        .p(px(12.))
        .rounded(px(8.))
        .border_1()
        .border_color(palette.status_accent_color().opacity(0.4))
        .bg(palette.status_accent_bg_color())
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(Spinner::new().small())
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text_color())
                                .child(format!(
                                    "Waiting for Google OAuth sign-in ({account})…"
                                )),
                        )
                        .child(
                            div()
                                .font_family(mono_font)
                                .text_size(px(11.5))
                                .text_color(palette.text_muted_color())
                                .child(if has_url {
                                    "Browser opened. Finish sign-in there or copy the authorization URL."
                                } else {
                                    "Preparing local loopback callback and authorization URL…"
                                }),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    Button::new("oauth-copy-url")
                        .outline()
                        .xsmall()
                        .disabled(!has_url)
                        .icon(IconName::Copy)
                        .label("Copy URL")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.copy_oauth_url(window, cx);
                        })),
                )
                .child(
                    Button::new("oauth-cancel")
                        .danger()
                        .outline()
                        .xsmall()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_google_oauth(window, cx);
                        })),
                ),
        )
        .into_any_element()
}

fn render_linked_groups_list(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    groups: Vec<LinkSnapshot>,
    cx: &mut Context<WorkspaceView>,
) -> AnyElement {
    if groups.is_empty() {
        return div()
            .text_size(px(12.))
            .text_color(palette.text_subtle_color())
            .child("Not used by any sync link.")
            .into_any_element();
    }

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(6.))
        .children(groups.into_iter().map(|group| {
            let group_id = group.id.clone();
            let chip_id = SharedString::from(format!("acct-linked-group-{}", group.id));
            div()
                .id(chip_id)
                .px(px(8.))
                .py(px(3.))
                .rounded(px(5.))
                .border_1()
                .border_color(palette.border_variant_color())
                .bg(palette.element_bg_color())
                .hover(move |s| s.bg(palette.element_hover_color()))
                .font_family(mono_font.clone())
                .text_size(px(11.5))
                .text_color(palette.text_color())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_route(
                        Route::Link {
                            group_id: group_id.clone(),
                        },
                        cx,
                    );
                }))
                .child(group.id)
        }))
        .into_any_element()
}

fn render_remote_lists_card(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    title: &'static str,
    state: &RemoteListsState,
    idle_hint: &'static str,
    on_load: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let badge = match state {
        RemoteListsState::Loaded(lists) => status_pill(
            palette,
            mono_font.clone(),
            format!("{}", lists.len()),
            StatusTone::Subtle,
        ),
        RemoteListsState::Loading => Spinner::new().xsmall().into_any_element(),
        RemoteListsState::Error(_) => status_pill(
            palette,
            mono_font.clone(),
            "error".to_string(),
            StatusTone::Err,
        ),
        RemoteListsState::Idle => div().into_any_element(),
    };

    let body: AnyElement = match state {
        RemoteListsState::Idle => div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(palette.text_subtle_color())
                    .child(idle_hint),
            )
            .child(
                Button::new("acct-empty-load-lists")
                    .outline()
                    .xsmall()
                    .label("Load lists")
                    .on_click(on_load),
            )
            .into_any_element(),
        RemoteListsState::Loading => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .text_size(px(12.))
            .text_color(palette.text_muted_color())
            .child(Spinner::new().xsmall())
            .child("Loading lists…")
            .into_any_element(),
        RemoteListsState::Error(err) => div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(8.))
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(palette.status_err_color().opacity(0.35))
            .bg(palette.status_err_bg_color())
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
                    .child(err.clone()),
            )
            .into_any_element(),
        RemoteListsState::Loaded(lists) if lists.is_empty() => div()
            .text_size(px(12.))
            .text_color(palette.text_subtle_color())
            .child("No lists returned.")
            .into_any_element(),
        RemoteListsState::Loaded(lists) => div()
            .flex()
            .flex_col()
            .rounded(px(6.))
            .border_1()
            .border_color(palette.border_color())
            .children(lists.iter().enumerate().map(|(idx, list)| {
                let row = div()
                    .px(px(10.))
                    .py(px(7.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .text_color(palette.text_color())
                                    .child(list.title.clone()),
                            )
                            .when(list.is_default, |this| {
                                this.child(status_pill(
                                    palette,
                                    mono_font.clone(),
                                    "~default".to_string(),
                                    StatusTone::Accent,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font.clone())
                            .text_size(px(11.))
                            .text_color(palette.text_subtle_color())
                            .child(list.id.clone()),
                    );
                if idx > 0 {
                    row.border_t_1().border_color(palette.border_color())
                } else {
                    row
                }
            }))
            .into_any_element(),
    };

    div()
        .w_full()
        .p(px(16.))
        .rounded(px(10.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.surface_color().opacity(0.45))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.text_color())
                        .child(title),
                )
                .child(badge),
        )
        .child(body)
        .into_any_element()
}

fn inspector_card(
    palette: TaskTwinePalette,
    title: &'static str,
    badge: AnyElement,
    body: impl IntoElement,
) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(260.))
        .p(px(14.))
        .rounded(px(10.))
        .border_1()
        .border_color(palette.border_color())
        .bg(palette.surface_color().opacity(0.45))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.text_color())
                        .child(title),
                )
                .child(badge),
        )
        .child(body)
        .into_any_element()
}

fn status_pill(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    label: String,
    tone: StatusTone,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(7.))
        .py(px(2.))
        .rounded(px(4.))
        .bg(tone.bg(palette))
        .text_color(tone.fg(palette))
        .font_family(mono_font)
        .text_size(px(10.5))
        .child(label)
        .into_any_element()
}

fn meta_kv_row(
    palette: TaskTwinePalette,
    mono_font: SharedString,
    key: &'static str,
    value: String,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(palette.text_subtle_color())
                .child(key),
        )
        .child(
            div()
                .font_family(mono_font)
                .text_size(px(11.5))
                .text_color(palette.text_color())
                .child(value),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tasktwine_service::platform::SubtasksProbeState;

    use super::format_subtasks_probe_state;

    #[test]
    fn format_subtasks_probe_state_reports_probe_independently_of_eventkit() {
        assert_eq!(format_subtasks_probe_state(None).0, "Not probed");
        assert_eq!(
            format_subtasks_probe_state(Some(&SubtasksProbeState::Available { readable_dbs: 2 })).0,
            "Available (2 db)"
        );
        let denied = format_subtasks_probe_state(Some(&SubtasksProbeState::PermissionDenied {
            path: PathBuf::from("/tmp/Stores"),
            detail: "Operation not permitted".to_string(),
        }));
        assert_eq!(denied.0, "Permission denied (Full Disk Access)");
        assert!(denied.1.unwrap().contains("Operation not permitted"));
        let unavailable = format_subtasks_probe_state(Some(&SubtasksProbeState::Unavailable {
            detail: "No store found".to_string(),
        }));
        assert_eq!(unavailable.0, "Unavailable");
        assert_eq!(unavailable.1.as_deref(), Some("No store found"));
        assert_eq!(
            format_subtasks_probe_state(Some(&SubtasksProbeState::Unsupported)).0,
            "Unsupported"
        );
    }

    #[test]
    fn resolve_google_credential_status_reads_each_slot_at_most_once() {
        use std::sync::{Arc, Mutex};
        use tasktwine_core::auth::{OAuthClientCredentials, OAuthToken, TokenStore};
        use tasktwine_core::config::AppConfig;
        use tasktwine_core::error::Result;

        struct CountingStore {
            calls: Arc<Mutex<Vec<String>>>,
            default_creds: Option<OAuthClientCredentials>,
            account_creds: Option<OAuthClientCredentials>,
            fail_default: bool,
        }

        impl TokenStore for CountingStore {
            fn load_token(&self, _account: &str) -> Result<Option<OAuthToken>> {
                Ok(None)
            }
            fn save_token(&self, _account: &str, _token: &OAuthToken) -> Result<()> {
                Ok(())
            }
            fn delete_token(&self, _account: &str) -> Result<()> {
                Ok(())
            }
            fn load_client_credentials(
                &self,
                account: &str,
            ) -> Result<Option<OAuthClientCredentials>> {
                self.calls.lock().unwrap().push(account.to_string());
                if account == "default" {
                    if self.fail_default {
                        return Err(tasktwine_core::error::TaskTwineError::Auth(
                            "keychain locked".to_string(),
                        ));
                    }
                    Ok(self.default_creds.clone())
                } else {
                    Ok(self.account_creds.clone())
                }
            }
            fn save_client_credentials(
                &self,
                _account: &str,
                _creds: &OAuthClientCredentials,
            ) -> Result<()> {
                Ok(())
            }
            fn delete_client_credentials(&self, _account: &str) -> Result<()> {
                Ok(())
            }
        }

        let cfg = AppConfig::empty();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let store = CountingStore {
            calls: calls.clone(),
            default_creds: None,
            account_creds: None,
            fail_default: false,
        };
        let (has_shared, _status) =
            super::resolve_google_credential_status(&cfg, &store, "default");
        assert!(!has_shared);
        assert_eq!(*calls.lock().unwrap(), vec!["default"]);

        let calls = Arc::new(Mutex::new(Vec::new()));
        let store = CountingStore {
            calls: calls.clone(),
            default_creds: None,
            account_creds: None,
            fail_default: false,
        };
        let (has_shared, _status) = super::resolve_google_credential_status(&cfg, &store, "work");
        assert!(!has_shared);
        assert_eq!(*calls.lock().unwrap(), vec!["default", "work"]);

        let calls = Arc::new(Mutex::new(Vec::new()));
        let store = CountingStore {
            calls: calls.clone(),
            default_creds: None,
            account_creds: None,
            fail_default: true,
        };
        let (has_shared, status) = super::resolve_google_credential_status(&cfg, &store, "work");
        assert!(!has_shared);
        assert!(matches!(
            status,
            super::GoogleCredentialSlotStatus::Error(msg) if msg.contains("keychain locked")
        ));
    }
}
