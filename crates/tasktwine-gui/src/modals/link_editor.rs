//! Add and Edit Sync Link modal dialogs with live list loading and conflict checks.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogButtonProps, DialogId};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, prelude::FluentBuilder as _, px,
};
use tasktwine_core::config::{
    AppConfig, DeletePolicy, GroupEndpoint, SnoozeSyncMode, SubtasksSqliteMode, SyncGroupConfig,
    validate_account_name,
};
use tasktwine_core::model::RemoteList;
use tasktwine_core::provider::ProviderKind;
use tasktwine_core::store::StateStore;
use tasktwine_service::manage::{
    AddSyncLinkRequest, SyncLinkMutationOutcome, add_sync_link, choose_apple_list_ref,
    choose_google_list_ref, find_conflicting_group, format_endpoint_label,
    is_same_kind_directional_delete_warning, list_google_containers, load_config,
    load_or_init_empty, remove_sync_link, update_sync_link,
};
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform;

use crate::runtime::AppRuntime;
use crate::state::Route;
use crate::theme::TaskTwinePalette;
use crate::views::account_view::RemoteListsState;
use crate::workspace::{DialogSubmitFn, ModalFooter, WorkspaceView, close_dialog_by_slot};

/// Sentinel value in the Apple Reminders list selector that switches to creating a new list.
pub const CREATE_APPLE_LIST_SENTINEL: &str = "__create_new_apple_list__";

/// Pure endpoint draft entry inside the sync-link editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDraft {
    pub provider: ProviderKind,
    pub account: Option<String>,
    pub list: String,
    pub create_new_apple_list: bool,
}

impl EndpointDraft {
    fn to_group_endpoint(&self) -> GroupEndpoint {
        GroupEndpoint {
            provider: self.provider,
            account: match self.provider {
                ProviderKind::Google => self.account.clone(),
                ProviderKind::Apple => None,
            },
            list: self.list.trim().to_string(),
        }
    }
}

/// Pure form draft validated before creating or updating a sync link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkEditorDraft {
    pub is_edit: bool,
    pub group_id: String,
    pub original_group_id: Option<String>,
    pub existing_groups: Vec<SyncGroupConfig>,
    pub endpoints: Vec<EndpointDraft>,
    pub only_scheduled: bool,
    pub include_completed: bool,
}

/// Validates a [`LinkEditorDraft`] for group ID, endpoint count, duplicates, and conflicts.
pub fn validate_link_editor_draft(draft: &LinkEditorDraft) -> Result<(), String> {
    let group_id = draft.group_id.trim();
    if group_id.is_empty() {
        return Err("Group ID must not be empty.".to_string());
    }
    if draft.is_edit {
        if let Some(original) = draft.original_group_id.as_deref()
            && group_id != original
        {
            return Err(format!("Group ID must remain '{original}' while editing."));
        }
    } else {
        let valid_chars = group_id.len() <= 64
            && group_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if !valid_chars {
            return Err("Group ID must match lowercase ASCII [a-z0-9_-]{1,64}.".to_string());
        }
        if draft
            .existing_groups
            .iter()
            .any(|group| group.id.trim() == group_id)
        {
            return Err(format!("Sync link '{group_id}' already exists."));
        }
    }

    if draft.endpoints.len() < 2 {
        return Err("A sync link requires at least 2 endpoints.".to_string());
    }

    let mut temp_config = AppConfig::empty();
    temp_config.groups = draft.existing_groups.clone();

    let mut seen: HashSet<(String, String)> = HashSet::new();
    for endpoint_draft in &draft.endpoints {
        match endpoint_draft.provider {
            ProviderKind::Google => {
                let Some(account) = endpoint_draft.account.as_deref() else {
                    return Err("Select a Google account for every Google endpoint.".to_string());
                };
                validate_account_name(account).map_err(|err| err.to_string())?;
            }
            ProviderKind::Apple => {
                if endpoint_draft.account.is_some() {
                    return Err(
                        "Apple Reminders endpoints must not specify an account.".to_string()
                    );
                }
            }
        }

        let list = endpoint_draft.list.trim();
        if list.is_empty() {
            return Err(if endpoint_draft.create_new_apple_list {
                "Enter a name for the new Apple Reminders list.".to_string()
            } else {
                "Select or enter a list name for every endpoint.".to_string()
            });
        }

        let endpoint = endpoint_draft.to_group_endpoint();
        let key = (endpoint.provider_instance_id(), list.to_string());
        if !seen.insert(key) {
            return Err(format!(
                "Duplicate endpoint: {} appears more than once.",
                format_endpoint_label(&endpoint)
            ));
        }

        if let Some(conflict) =
            find_conflicting_group(&temp_config, &endpoint, draft.original_group_id.as_deref())
        {
            return Err(format!(
                "Endpoint {} is already linked in group '{}'.",
                format_endpoint_label(&endpoint),
                conflict.id
            ));
        }
    }

    Ok(())
}

/// Suggests a valid, unique group ID from the configured endpoints.
pub fn suggest_link_group_id(
    existing_groups: &[SyncGroupConfig],
    endpoints: &[EndpointDraft],
) -> String {
    let mut temp = AppConfig::empty();
    temp.groups = existing_groups.to_vec();
    let lists: Vec<&str> = endpoints
        .iter()
        .map(|ep| ep.list.trim())
        .filter(|list| !list.is_empty())
        .take(2)
        .collect();
    let hint = if lists.is_empty() {
        "link".to_string()
    } else {
        lists.join("-")
    };
    temp.suggest_group_id(&hint)
}

/// Reports whether normalized endpoint mappings changed between saved and edited states.
pub fn endpoints_changed(before: &[GroupEndpoint], after: &[GroupEndpoint]) -> bool {
    let normalize = |eps: &[GroupEndpoint]| {
        let mut items: Vec<(String, String)> = eps
            .iter()
            .map(|ep| (ep.provider_instance_id(), ep.list.trim().to_string()))
            .collect();
        items.sort();
        items
    };
    normalize(before) != normalize(after)
}

/// Result of persisting a sync link create or edit operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkSaveOutcome {
    Saved(SyncLinkMutationOutcome),
    SavedWithoutFullSyncReset {
        outcome: SyncLinkMutationOutcome,
        reset_error: String,
    },
}

/// Persists a new or edited sync link and attempts a full-sync watermark reset on endpoint edits.
///
/// When `update_sync_link` already committed `config.toml` and `reset_group_full_sync` subsequently
/// fails, returns [`LinkSaveOutcome::SavedWithoutFullSyncReset`] so callers can refresh config state
/// and surface the partial failure without discarding the saved edit.
pub(crate) fn persist_link_save(
    paths: &AppPaths,
    is_edit_save: bool,
    group_id: String,
    endpoints: Vec<GroupEndpoint>,
    only_scheduled: bool,
    include_completed: bool,
    original_endpoints: &[GroupEndpoint],
) -> tasktwine_core::error::Result<LinkSaveOutcome> {
    if is_edit_save {
        let group = SyncGroupConfig {
            id: group_id.clone(),
            only_scheduled,
            include_completed,
            endpoints: endpoints.clone(),
        };
        let mut outcome = update_sync_link(paths, group)?;
        let removed_endpoint = original_endpoints.len() > endpoints.len();
        if removed_endpoint && paths.state_db_path.exists() {
            // Match CLI endpoint removal by purging stale group mappings for the removed endpoint.
            match StateStore::open(&paths.state_db_path)
                .and_then(|store| store.delete_group(&group_id))
            {
                Ok(deleted) => {
                    outcome.full_sync_reset = outcome.full_sync_reset || deleted;
                }
                Err(err) => {
                    return Ok(LinkSaveOutcome::SavedWithoutFullSyncReset {
                        outcome,
                        reset_error: err.to_string(),
                    });
                }
            }
        } else if endpoints_changed(original_endpoints, &endpoints)
            && !outcome.full_sync_reset
            && paths.state_db_path.exists()
        {
            match StateStore::open(&paths.state_db_path)
                .and_then(|store| store.reset_group_full_sync(&group_id))
            {
                Ok(reset) => {
                    outcome.full_sync_reset = reset;
                }
                Err(err) => {
                    return Ok(LinkSaveOutcome::SavedWithoutFullSyncReset {
                        outcome,
                        reset_error: err.to_string(),
                    });
                }
            }
        }
        Ok(LinkSaveOutcome::Saved(outcome))
    } else {
        let outcome = add_sync_link(
            paths,
            AddSyncLinkRequest {
                id: Some(group_id),
                endpoints,
                only_scheduled,
                include_completed,
            },
        )?;
        Ok(LinkSaveOutcome::Saved(outcome))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum EndpointSource {
    Google(String),
    Apple,
}

impl EndpointSource {
    fn from_endpoint(provider: ProviderKind, account: Option<&str>) -> Option<Self> {
        match provider {
            ProviderKind::Google => account.map(|name| Self::Google(name.to_string())),
            ProviderKind::Apple => Some(Self::Apple),
        }
    }

    fn provider_kind(&self) -> ProviderKind {
        match self {
            Self::Google(_) => ProviderKind::Google,
            Self::Apple => ProviderKind::Apple,
        }
    }

    fn account(&self) -> Option<String> {
        match self {
            Self::Google(name) => Some(name.clone()),
            Self::Apple => None,
        }
    }
}

#[derive(Debug, Clone)]
struct SourceItem {
    label: SharedString,
    value: EndpointSource,
}

impl SelectItem for SourceItem {
    type Value = EndpointSource;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

#[derive(Debug, Clone)]
struct ListChoiceItem {
    label: SharedString,
    value: String,
}

impl SelectItem for ListChoiceItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

fn build_source_items(google_accounts: &[String], supports_apple: bool) -> Vec<SourceItem> {
    let mut items: Vec<SourceItem> = google_accounts
        .iter()
        .map(|account| SourceItem {
            label: format!("google:{account}").into(),
            value: EndpointSource::Google(account.clone()),
        })
        .collect();
    if supports_apple {
        items.push(SourceItem {
            label: "apple:reminders".into(),
            value: EndpointSource::Apple,
        });
    }
    items
}

fn build_list_choice_items(
    source: &EndpointSource,
    lists: &[RemoteList],
    current_value: &str,
) -> Vec<ListChoiceItem> {
    let mut items = Vec::new();
    let mut seen_values = HashSet::new();

    for list in lists {
        let value = match source {
            EndpointSource::Google(_) => choose_google_list_ref(list, lists),
            EndpointSource::Apple => choose_apple_list_ref(list, lists),
        };
        let label = match source {
            EndpointSource::Google(_) if list.is_default => format!("{} (~default)", list.title),
            _ => list.title.clone(),
        };
        seen_values.insert(value.clone());
        items.push(ListChoiceItem {
            label: label.into(),
            value,
        });
    }

    let trimmed_current = current_value.trim();
    if !trimmed_current.is_empty() && !seen_values.contains(trimmed_current) {
        items.insert(
            0,
            ListChoiceItem {
                label: format!("{trimmed_current} (current)").into(),
                value: trimmed_current.to_string(),
            },
        );
    }

    if *source == EndpointSource::Apple {
        items.push(ListChoiceItem {
            label: "+ Create new Apple Reminders list…".into(),
            value: CREATE_APPLE_LIST_SENTINEL.to_string(),
        });
    }

    items
}

struct EndpointRowState {
    id: u64,
    provider: ProviderKind,
    account: Option<String>,
    list: String,
    create_new_apple_list: bool,
    manual_mode: bool,
    source_select: Entity<SelectState<SearchableVec<SourceItem>>>,
    list_select: Entity<SelectState<SearchableVec<ListChoiceItem>>>,
    custom_list_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl EndpointRowState {
    fn source(&self) -> Option<EndpointSource> {
        EndpointSource::from_endpoint(self.provider, self.account.as_deref())
    }

    fn to_draft(&self) -> EndpointDraft {
        EndpointDraft {
            provider: self.provider,
            account: self.account.clone(),
            list: self.list.clone(),
            create_new_apple_list: self.create_new_apple_list,
        }
    }
}

struct LinkEditorDialogBody {
    palette: TaskTwinePalette,
    mono_font: SharedString,
    paths: AppPaths,
    runtime: AppRuntime,
    is_edit: bool,
    original_group: Option<SyncGroupConfig>,
    existing_groups: Vec<SyncGroupConfig>,
    google_accounts: Vec<String>,
    supports_apple: bool,
    delete_policy: DeletePolicy,
    only_scheduled: bool,
    include_completed: bool,
    group_id_dirty: bool,
    next_row_id: u64,
    rows: Vec<EndpointRowState>,
    cached_lists: HashMap<EndpointSource, Vec<RemoteList>>,
    loading_sources: HashSet<EndpointSource>,
    source_errors: HashMap<EndpointSource, String>,
    group_id_input: Entity<InputState>,
    submitting: bool,
    error: Option<String>,
    dialog_id_slot: Rc<Cell<Option<DialogId>>>,
    workspace_weak: gpui_kit::WeakEntity<WorkspaceView>,
    _subscriptions: Vec<Subscription>,
    _load_tasks: Vec<Task<()>>,
}

impl LinkEditorDialogBody {
    #[allow(clippy::too_many_arguments)]
    fn new(
        palette: TaskTwinePalette,
        mono_font: SharedString,
        paths: AppPaths,
        runtime: AppRuntime,
        config: AppConfig,
        original_group: Option<SyncGroupConfig>,
        supports_apple: bool,
        initial_google_lists: HashMap<String, Vec<RemoteList>>,
        initial_apple_lists: Option<Vec<RemoteList>>,
        dialog_id_slot: Rc<Cell<Option<DialogId>>>,
        workspace_weak: gpui_kit::WeakEntity<WorkspaceView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_edit = original_group.is_some();
        let google_accounts = config.configured_google_accounts();
        let initial_group_id = original_group
            .as_ref()
            .map(|g| g.id.clone())
            .unwrap_or_default();
        let only_scheduled = original_group.as_ref().is_some_and(|g| g.only_scheduled);
        let include_completed = original_group
            .as_ref()
            .map(|g| g.include_completed)
            .unwrap_or(true);

        let group_id_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("personal-tasks");
            if !initial_group_id.is_empty() {
                input.set_value(initial_group_id.clone(), window, cx);
            }
            input
        });

        let group_id_sub = cx.subscribe(&group_id_input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.group_id_dirty = true;
                this.error = None;
                cx.notify();
            }
        });

        let mut cached_lists = HashMap::new();
        for (account, lists) in initial_google_lists {
            cached_lists.insert(EndpointSource::Google(account), lists);
        }
        if let Some(lists) = initial_apple_lists {
            cached_lists.insert(EndpointSource::Apple, lists);
        }

        let mut body = Self {
            palette,
            mono_font,
            paths,
            runtime,
            is_edit,
            original_group: original_group.clone(),
            existing_groups: config.groups,
            google_accounts,
            supports_apple,
            delete_policy: config.sync.delete_policy,
            only_scheduled,
            include_completed,
            group_id_dirty: is_edit,
            next_row_id: 1,
            rows: Vec::new(),
            cached_lists,
            loading_sources: HashSet::new(),
            source_errors: HashMap::new(),
            group_id_input,
            submitting: false,
            error: None,
            dialog_id_slot,
            workspace_weak,
            _subscriptions: vec![group_id_sub],
            _load_tasks: Vec::new(),
        };

        if let Some(group) = original_group {
            for ep in group.endpoints {
                let account = if ep.provider == ProviderKind::Google {
                    Some(ep.account_name().to_string())
                } else {
                    None
                };
                body.push_row(ep.provider, account, ep.list, window, cx);
            }
        } else {
            let first_google = body.google_accounts.first().cloned();
            if let Some(first) = first_google {
                body.push_row(
                    ProviderKind::Google,
                    Some(first.clone()),
                    String::new(),
                    window,
                    cx,
                );
                if body.supports_apple {
                    body.push_row(ProviderKind::Apple, None, String::new(), window, cx);
                } else {
                    let second = body.google_accounts.get(1).cloned().unwrap_or(first);
                    body.push_row(
                        ProviderKind::Google,
                        Some(second),
                        String::new(),
                        window,
                        cx,
                    );
                }
            } else if body.supports_apple {
                body.push_row(ProviderKind::Apple, None, String::new(), window, cx);
                body.push_row(ProviderKind::Apple, None, String::new(), window, cx);
            }
        }

        body.maybe_update_suggested_group_id(window, cx);
        body
    }

    fn push_row(
        &mut self,
        provider: ProviderKind,
        account: Option<String>,
        list: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row_id = self.next_row_id;
        self.next_row_id = self.next_row_id.wrapping_add(1);

        let mut accounts = self.google_accounts.clone();
        if provider == ProviderKind::Google
            && let Some(ref acct) = account
            && !accounts.iter().any(|existing| existing == acct)
        {
            accounts.push(acct.clone());
            self.google_accounts.push(acct.clone());
        }
        let source_items = build_source_items(&accounts, self.supports_apple);
        let initial_source = EndpointSource::from_endpoint(provider, account.as_deref());
        let source_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(source_items), None, window, cx));
        if let Some(ref src) = initial_source {
            source_select.update(cx, |select, cx| {
                select.set_selected_value(src, window, cx);
            });
        }

        let cached_for_source = initial_source
            .as_ref()
            .and_then(|src| self.cached_lists.get(src))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let list_items = initial_source
            .as_ref()
            .map(|src| build_list_choice_items(src, cached_for_source, &list))
            .unwrap_or_default();
        let list_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(list_items), None, window, cx));
        if !list.trim().is_empty() {
            list_select.update(cx, |select, cx| {
                select.set_selected_value(&list.trim().to_string(), window, cx);
            });
        }

        let custom_list_input = cx.new(|cx| {
            let placeholder = if provider == ProviderKind::Apple {
                "Apple Reminders list name…"
            } else {
                "~default or list title/ID"
            };
            let mut input = InputState::new(window, cx).placeholder(placeholder);
            if !list.is_empty() {
                input.set_value(list.clone(), window, cx);
            }
            input
        });

        let source_sub =
            cx.subscribe_in(&source_select, window, move |this, _, event, window, cx| {
                if let SelectEvent::Confirm(Some(new_source)) = event {
                    this.handle_source_changed(row_id, new_source.clone(), window, cx);
                }
            });
        let list_sub = cx.subscribe_in(&list_select, window, move |this, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(choice)) = event {
                this.handle_list_selected(row_id, choice.clone(), window, cx);
            }
        });
        let custom_sub = cx.subscribe_in(
            &custom_list_input,
            window,
            move |this, input, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    if let Some(row) = this.rows.iter_mut().find(|r| r.id == row_id) {
                        row.list = value;
                    }
                    this.error = None;
                    this.maybe_update_suggested_group_id(window, cx);
                    cx.notify();
                }
            },
        );

        self.rows.push(EndpointRowState {
            id: row_id,
            provider,
            account,
            list,
            create_new_apple_list: false,
            manual_mode: false,
            source_select,
            list_select,
            custom_list_input,
            _subscriptions: vec![source_sub, list_sub, custom_sub],
        });
    }

    fn handle_source_changed(
        &mut self,
        row_id: u64,
        new_source: EndpointSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cached = self
            .cached_lists
            .get(&new_source)
            .cloned()
            .unwrap_or_default();
        if let Some(row) = self.rows.iter_mut().find(|r| r.id == row_id) {
            row.provider = new_source.provider_kind();
            row.account = new_source.account();
            row.create_new_apple_list = false;
            row.manual_mode = false;
            row.list.clear();
            let items = build_list_choice_items(&new_source, &cached, "");
            row.list_select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(items), window, cx);
                select.set_selected_index(None, window, cx);
            });
            row.custom_list_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
        }
        self.error = None;
        self.maybe_update_suggested_group_id(window, cx);
        cx.notify();
    }

    fn handle_list_selected(
        &mut self,
        row_id: u64,
        choice: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows.iter_mut().find(|r| r.id == row_id) {
            if choice == CREATE_APPLE_LIST_SENTINEL {
                if !row.create_new_apple_list {
                    row.create_new_apple_list = true;
                    row.list.clear();
                    row.custom_list_input.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                    });
                }
                row.manual_mode = false;
                row.custom_list_input.focus_handle(cx).focus(window, cx);
            } else {
                row.create_new_apple_list = false;
                row.manual_mode = false;
                row.list = choice.clone();
                row.custom_list_input.update(cx, |input, cx| {
                    input.set_value(choice, window, cx);
                });
            }
        }
        self.error = None;
        self.maybe_update_suggested_group_id(window, cx);
        cx.notify();
    }

    fn load_lists_for_source(
        &mut self,
        source: EndpointSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loading_sources.contains(&source) {
            return;
        }
        self.loading_sources.insert(source.clone());
        self.source_errors.remove(&source);
        cx.notify();

        let paths = self.paths.clone();
        let source_task = source.clone();
        let (rx, _handle) = self.runtime.spawn_future(async move {
            match source_task {
                EndpointSource::Google(account) => list_google_containers(&paths, &account).await,
                EndpointSource::Apple => {
                    let config = load_or_init_empty(&paths.config_path).ok();
                    let (subtasks, snooze) = config
                        .map(|cfg| {
                            (
                                cfg.providers.apple.subtasks_sqlite,
                                cfg.sync.snooze_sync_mode,
                            )
                        })
                        .unwrap_or((SubtasksSqliteMode::default(), SnoozeSyncMode::default()));
                    let local =
                        platform::build_local_provider(subtasks, snooze).ok_or_else(|| {
                            tasktwine_core::error::TaskTwineError::Internal(
                                "Apple Reminders is unavailable on this platform".to_string(),
                            )
                        })?;
                    local.as_task_provider().list_containers().await
                }
            }
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update_in(cx, |body, window, cx| {
                body.loading_sources.remove(&source);
                match outcome {
                    Ok(Ok(lists)) => {
                        body.cached_lists.insert(source.clone(), lists.clone());
                        let workspace_weak = body.workspace_weak.clone();
                        let source_for_ws = source.clone();
                        let lists_for_ws = lists.clone();
                        let _ = workspace_weak.update(cx, |ws, cx| {
                            match source_for_ws {
                                EndpointSource::Google(acct) => {
                                    ws.google_remote_lists
                                        .insert(acct, RemoteListsState::Loaded(lists_for_ws));
                                }
                                EndpointSource::Apple => {
                                    ws.apple_remote_lists = RemoteListsState::Loaded(lists_for_ws);
                                }
                            }
                            cx.notify();
                        });

                        for row in &body.rows {
                            if row.source().as_ref() == Some(&source) {
                                let items = build_list_choice_items(&source, &lists, &row.list);
                                let current_list = row.list.trim().to_string();
                                let create_new = row.create_new_apple_list;
                                row.list_select.update(cx, |select, cx| {
                                    select.set_items(SearchableVec::new(items), window, cx);
                                    if create_new {
                                        select.set_selected_value(
                                            &CREATE_APPLE_LIST_SENTINEL.to_string(),
                                            window,
                                            cx,
                                        );
                                    } else if !current_list.is_empty() {
                                        select.set_selected_value(&current_list, window, cx);
                                    }
                                });
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        body.source_errors.insert(source.clone(), err.to_string());
                    }
                    Err(_) => {
                        body.source_errors.insert(
                            source.clone(),
                            "List loading task terminated unexpectedly.".to_string(),
                        );
                    }
                }
                cx.notify();
            });
        });
        self._load_tasks.push(task);
    }

    fn apply_suggested_group_id(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_edit {
            return;
        }
        let endpoints: Vec<EndpointDraft> =
            self.rows.iter().map(EndpointRowState::to_draft).collect();
        let suggested = suggest_link_group_id(&self.existing_groups, &endpoints);
        self.group_id_dirty = false;
        self.group_id_input.update(cx, |input, cx| {
            input.set_value(suggested, window, cx);
        });
        self.group_id_dirty = false;
    }

    fn maybe_update_suggested_group_id(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_edit && !self.group_id_dirty {
            let endpoints: Vec<EndpointDraft> =
                self.rows.iter().map(EndpointRowState::to_draft).collect();
            let suggested = suggest_link_group_id(&self.existing_groups, &endpoints);
            self.group_id_input.update(cx, |input, cx| {
                input.set_value(suggested, window, cx);
            });
            self.group_id_dirty = false;
        }
    }

    fn draft(&self, cx: &App) -> LinkEditorDraft {
        LinkEditorDraft {
            is_edit: self.is_edit,
            group_id: self.group_id_input.read(cx).value().to_string(),
            original_group_id: self.original_group.as_ref().map(|g| g.id.clone()),
            existing_groups: self.existing_groups.clone(),
            endpoints: self.rows.iter().map(EndpointRowState::to_draft).collect(),
            only_scheduled: self.only_scheduled,
            include_completed: self.include_completed,
        }
    }

    fn confirm_remove_link(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref group) = self.original_group else {
            return;
        };
        let group_id = group.id.clone();
        let paths = self.paths.clone();
        let runtime = self.runtime.clone();
        let workspace_weak = self.workspace_weak.clone();
        let editor_dialog_id = self.dialog_id_slot.get();
        let body_weak = cx.entity().downgrade();

        window.open_alert_dialog(cx, move |alert, _, _| {
            let group_id = group_id.clone();
            let group_id_ok = group_id.clone();
            let paths = paths.clone();
            let runtime = runtime.clone();
            let workspace_weak = workspace_weak.clone();
            let body_weak = body_weak.clone();

            alert
                .title(format!("Remove sync link '{group_id}'?"))
                .description(
                    "Remote tasks in Google Tasks and Apple Reminders will not be deleted. Only this link configuration and its local sync state are removed.",
                )
                .button_props(
                    DialogButtonProps::default()
                        .show_cancel(true)
                        .cancel_text("Cancel")
                        .ok_text("Remove link")
                        .ok_variant(ButtonVariant::Danger)
                        .on_ok(move |_, window, cx| {
                    let group_task = group_id_ok.clone();
                    let paths = paths.clone();
                    let (rx, _handle) = runtime
                        .spawn_blocking(move || remove_sync_link(&paths, &group_task));
                    let workspace_weak = workspace_weak.clone();
                    let body_weak = body_weak.clone();
                    let group_msg = group_id_ok.clone();

                    window
                        .spawn(cx, async move |cx| {
                            let outcome = rx.recv().await;
                            let _ = cx.update(|window, cx| match outcome {
                                Ok(Ok(_)) => {
                                    if let Some(id) = editor_dialog_id {
                                        window.close_dialog_by_id(id, cx);
                                    }
                                    if let Some(ws) = workspace_weak.upgrade() {
                                        ws.update(cx, |view, cx| {
                                            view.state.selected_task_id = None;
                                            view.state.link_tasks = None;
                                            view.notify_config_changed(
                                                format!(
                                                    "Removed sync link '{group_msg}' (remote tasks kept intact)."
                                                ),
                                                window,
                                                cx,
                                            );
                                            view.request_full_refresh(cx);
                                        });
                                    }
                                }
                                Ok(Err(err)) => {
                                    let _ = body_weak.update(cx, |state, cx| {
                                        state.error = Some(err.to_string());
                                        cx.notify();
                                    });
                                    window.push_notification(
                                        Notification::error(format!(
                                            "Failed to remove sync link: {err}"
                                        )),
                                        cx,
                                    );
                                }
                                Err(_) => {
                                    window.push_notification(
                                        Notification::error(
                                            "Remove sync link task terminated unexpectedly.",
                                        ),
                                        cx,
                                    );
                                }
                            });
                        })
                        .detach();
                    true
                }))
        });
    }

    fn live_warnings(&self) -> (Vec<String>, bool) {
        let mut warnings = Vec::new();
        let mut temp = AppConfig::empty();
        temp.groups = self.existing_groups.clone();
        let ignore = self.original_group.as_ref().map(|g| g.id.as_str());

        let mut valid_eps = Vec::new();
        for row in &self.rows {
            if !row.list.trim().is_empty() {
                let ep = row.to_draft().to_group_endpoint();
                if let Some(conflict) = find_conflicting_group(&temp, &ep, ignore) {
                    warnings.push(format!(
                        "{} is already linked in '{}'.",
                        format_endpoint_label(&ep),
                        conflict.id
                    ));
                }
                valid_eps.push(ep);
            }
        }

        if valid_eps.len() >= 2 {
            let candidate_group = SyncGroupConfig {
                id: self
                    .original_group
                    .as_ref()
                    .map(|g| g.id.clone())
                    .unwrap_or_else(|| "link".to_string()),
                only_scheduled: self.only_scheduled,
                include_completed: self.include_completed,
                endpoints: valid_eps.clone(),
            };
            if let Some(warn) =
                is_same_kind_directional_delete_warning(&candidate_group, self.delete_policy)
            {
                warnings.push(warn);
            }
        }

        let resets_full_sync = if let Some(ref original) = self.original_group {
            let relaxed = (original.only_scheduled && !self.only_scheduled)
                || (!original.include_completed && self.include_completed);
            let eps_changed = valid_eps.len() == self.rows.len()
                && endpoints_changed(&original.endpoints, &valid_eps);
            relaxed || eps_changed
        } else {
            false
        };

        (warnings, resets_full_sync)
    }
}

impl Render for LinkEditorDialogBody {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let mono_font = self.mono_font.clone();
        let can_remove_row = self.rows.len() > 2;
        let (live_warnings, resets_full_sync) = self.live_warnings();
        let no_sources = self.google_accounts.is_empty() && !self.supports_apple;

        let mut row_elements = Vec::with_capacity(self.rows.len());
        for (idx, row) in self.rows.iter().enumerate() {
            let row_id = row.id;
            let source = row.source();
            let is_loading = source
                .as_ref()
                .is_some_and(|src| self.loading_sources.contains(src));
            let source_error = source
                .as_ref()
                .and_then(|src| self.source_errors.get(src).cloned());
            let has_cached_lists = source
                .as_ref()
                .is_some_and(|src| self.cached_lists.contains_key(src));
            let show_dropdown = has_cached_lists && !row.manual_mode;
            let show_custom_input = !show_dropdown || row.create_new_apple_list;
            let is_apple = row.provider == ProviderKind::Apple;
            let load_source = source.clone();

            row_elements.push(
                div()
                    .w_full()
                    .p(px(10.))
                    .rounded(px(8.))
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
                                    .font_family(mono_font.clone())
                                    .text_size(px(11.))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(palette.text_subtle_color())
                                    .child(format!("Endpoint {}", idx + 1)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .when_some(load_source, |actions, src| {
                                        actions.child(
                                            Button::new(SharedString::from(format!(
                                                "link-ep-load-{row_id}"
                                            )))
                                            .ghost()
                                            .xsmall()
                                            .disabled(is_loading)
                                            .label(if is_loading {
                                                "Loading…"
                                            } else if has_cached_lists {
                                                "Reload lists"
                                            } else {
                                                "Load lists"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.load_lists_for_source(src.clone(), window, cx);
                                            })),
                                        )
                                    })
                                    .when(
                                        has_cached_lists && !row.create_new_apple_list,
                                        |actions| {
                                            actions.child(
                                                Button::new(SharedString::from(format!(
                                                    "link-ep-manual-{row_id}"
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .label(if row.manual_mode {
                                                    "Pick list"
                                                } else {
                                                    "Type manually"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(target) = this
                                                        .rows
                                                        .iter_mut()
                                                        .find(|r| r.id == row_id)
                                                    {
                                                        target.manual_mode = !target.manual_mode;
                                                    }
                                                    cx.notify();
                                                })),
                                            )
                                        },
                                    )
                                    .when(can_remove_row, |actions| {
                                        actions.child(
                                            Button::new(SharedString::from(format!(
                                                "link-ep-remove-{row_id}"
                                            )))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Delete)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if this.rows.len() > 2 {
                                                    this.rows.retain(|r| r.id != row_id);
                                                    this.error = None;
                                                    this.maybe_update_suggested_group_id(
                                                        window, cx,
                                                    );
                                                    cx.notify();
                                                }
                                            })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div().w(px(176.)).flex_shrink_0().child(
                                    Select::new(&row.source_select)
                                        .small()
                                        .placeholder("Provider / account…"),
                                ),
                            )
                            .when(show_dropdown, |flex_row| {
                                flex_row.child(
                                    div().flex_1().min_w_0().child(
                                        Select::new(&row.list_select)
                                            .small()
                                            .placeholder("Select list…"),
                                    ),
                                )
                            })
                            .when(!show_dropdown, |flex_row| {
                                flex_row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&row.custom_list_input).small()),
                                )
                            }),
                    )
                    .when(show_dropdown && show_custom_input, |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(palette.text_muted_color())
                                        .child(if is_apple {
                                            "New Apple Reminders list name (created on first sync):"
                                        } else {
                                            "List title or ID:"
                                        }),
                                )
                                .child(Input::new(&row.custom_list_input).small()),
                        )
                    })
                    .when(is_loading, |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(11.))
                                .text_color(palette.text_muted_color())
                                .child(Spinner::new().xsmall())
                                .child("Loading remote lists…"),
                        )
                    })
                    .when_some(source_error, |col, err| {
                        col.child(
                            div()
                                .text_size(px(11.))
                                .text_color(palette.status_err_color())
                                .child(format!("Could not load lists: {err}")),
                        )
                    }),
            );
        }

        div()
            .id("link-editor-body")
            .w_full()
            .max_h(px(520.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(14.))
            .when(no_sources, |this| {
                this.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.status_warn_color().opacity(0.35))
                        .bg(palette.status_warn_bg_color())
                        .text_size(px(12.))
                        .text_color(palette.text_color())
                        .child("No accounts are configured yet. Add a Google account first."),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(palette.text_color())
                                    .child("Group ID"),
                            )
                            .when(!self.is_edit, |row| {
                                row.child(
                                    Button::new("link-editor-suggest-id")
                                        .ghost()
                                        .xsmall()
                                        .label("Suggest")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_suggested_group_id(window, cx);
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .child(Input::new(&self.group_id_input).small().disabled(self.is_edit)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(palette.text_color())
                                    .child("Endpoints (2 or more)"),
                            )
                            .child(
                                Button::new("link-editor-add-endpoint")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .disabled(no_sources)
                                    .label("Add endpoint")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let (provider, account) =
                                            if let Some(acct) = this.google_accounts.first() {
                                                (ProviderKind::Google, Some(acct.clone()))
                                            } else {
                                                (ProviderKind::Apple, None)
                                            };
                                        this.push_row(provider, account, String::new(), window, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .children(row_elements),
            )
            .child(
                div()
                    .p(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(palette.border_color())
                    .bg(palette.surface_color().opacity(0.35))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(palette.text_color())
                                            .child("Only scheduled tasks"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(palette.text_subtle_color())
                                            .child("Ignore unscheduled tasks when syncing this link."),
                                    ),
                            )
                            .child(
                                Switch::new("link-editor-only-scheduled")
                                    .checked(self.only_scheduled)
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        this.only_scheduled = *checked;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .pt(px(8.))
                            .border_t_1()
                            .border_color(palette.border_color())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(palette.text_color())
                                            .child("Include completed tasks"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(palette.text_subtle_color())
                                            .child("Keep completed tasks synchronized across endpoints."),
                                    ),
                            )
                            .child(
                                Switch::new("link-editor-include-completed")
                                    .checked(self.include_completed)
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        this.include_completed = *checked;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when(resets_full_sync, |this| {
                let removes_endpoint = self
                    .original_group
                    .as_ref()
                    .is_some_and(|orig| orig.endpoints.len() > self.rows.len());
                let notice = if removes_endpoint {
                    "Saving clears local sync state for this link so remaining endpoints reconcile cleanly on the next sync."
                } else {
                    "Saving resets the full-sync watermark so tasks reconcile on the next sync."
                };
                this.child(
                    div()
                        .p(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.status_accent_color().opacity(0.35))
                        .bg(palette.status_accent_bg_color())
                        .text_size(px(11.5))
                        .text_color(palette.text_color())
                        .child(notice),
                )
            })
            .when(!live_warnings.is_empty(), |this| {
                this.child(
                    div()
                        .p(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.status_warn_color().opacity(0.35))
                        .bg(palette.status_warn_bg_color())
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .children(live_warnings.into_iter().map(|warning| {
                            div()
                                .text_size(px(11.5))
                                .text_color(palette.text_color())
                                .child(format!("• {warning}"))
                        })),
                )
            })
            .when_some(self.error.clone(), |this, err| {
                this.child(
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
                                .child(err),
                        ),
                )
            })
            .when(self.is_edit, |this| {
                this.child(
                    div()
                        .pt(px(6.))
                        .border_t_1()
                        .border_color(palette.border_color())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(palette.text_subtle_color())
                                .child("Removing a link keeps all remote tasks intact."),
                            )
                        .child(
                            Button::new("link-editor-remove-link")
                                .danger()
                                .outline()
                                .xsmall()
                                .disabled(self.submitting)
                                .label("Remove link…")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.submitting {
                                        return;
                                    }
                                    this.confirm_remove_link(window, cx);
                                })),
                        ),
                )
            })
    }
}

/// Opens the Add Sync Link modal dialog.
pub fn open_add_link_dialog(
    view: &mut WorkspaceView,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    open_link_editor_with_load(view, None, window, cx);
}

/// Opens the Edit Sync Link modal dialog for `group_id`.
pub fn open_edit_link_dialog(
    view: &mut WorkspaceView,
    group_id: &str,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    open_link_editor_with_load(view, Some(group_id.to_string()), window, cx);
}

fn open_link_editor_with_load(
    view: &mut WorkspaceView,
    edit_group_id: Option<String>,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let paths = view.state.paths.clone();
    let runtime = view.runtime.clone();
    let edit_group_id_task = edit_group_id.clone();

    let (rx, _handle) = runtime.spawn_blocking(move || {
        let config = match edit_group_id_task {
            Some(_) => load_config(&paths.config_path)?,
            None => load_or_init_empty(&paths.config_path)?,
        };
        let target = match edit_group_id_task {
            Some(id) => Some(
                config
                    .groups
                    .iter()
                    .find(|g| g.id == id)
                    .cloned()
                    .ok_or_else(|| {
                        tasktwine_core::error::TaskTwineError::NotFound(format!(
                            "sync group '{id}'"
                        ))
                    })?,
            ),
            None => None,
        };
        Ok::<_, tasktwine_core::error::TaskTwineError>((config, target))
    });

    cx.spawn_in(window, async move |this, cx| {
        let outcome = rx.recv().await;
        let _ = this.update_in(cx, |ws, window, cx| match outcome {
            Ok(Ok((config, target_group))) => {
                present_link_editor_dialog(ws, config, target_group, window, cx);
            }
            Ok(Err(err)) => {
                window.push_notification(
                    Notification::error(format!("Could not open sync link editor: {err}")),
                    cx,
                );
            }
            Err(_) => {
                window.push_notification(
                    Notification::error("Failed to load sync link configuration."),
                    cx,
                );
            }
        });
    })
    .detach();
}

fn present_link_editor_dialog(
    view: &mut WorkspaceView,
    config: AppConfig,
    original_group: Option<SyncGroupConfig>,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let palette = view.palette;
    let mono_font = view.mono_font(cx);
    let paths = view.state.paths.clone();
    let runtime = view.runtime.clone();
    let supports_apple = view.state.capabilities.supports_apple_reminders;
    let is_edit = original_group.is_some();
    let title = match &original_group {
        Some(group) => format!("Edit sync link · {}", group.id),
        None => "Add sync link".to_string(),
    };
    let ok_label = if is_edit {
        "Save changes"
    } else {
        "Create link"
    };

    let mut initial_google_lists = HashMap::new();
    for (account, state) in &view.google_remote_lists {
        if let RemoteListsState::Loaded(lists) = state {
            initial_google_lists.insert(account.clone(), lists.clone());
        }
    }
    let initial_apple_lists = match &view.apple_remote_lists {
        RemoteListsState::Loaded(lists) => Some(lists.clone()),
        _ => None,
    };

    let dialog_id_slot: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
    let workspace_weak = cx.entity().downgrade();
    let original_endpoints = original_group
        .as_ref()
        .map(|g| g.endpoints.clone())
        .unwrap_or_default();

    let body = cx.new(|cx| {
        LinkEditorDialogBody::new(
            palette,
            mono_font,
            paths.clone(),
            runtime.clone(),
            config,
            original_group,
            supports_apple,
            initial_google_lists,
            initial_apple_lists,
            dialog_id_slot.clone(),
            workspace_weak.clone(),
            window,
            cx,
        )
    });

    let body_submit = body.clone();
    let dialog_id_for_ok = dialog_id_slot.clone();
    let workspace_for_ok = workspace_weak.clone();
    let paths_for_ok = paths.clone();
    let runtime_for_ok = runtime.clone();
    let orig_eps_for_ok = original_endpoints.clone();
    let on_ok: DialogSubmitFn = Rc::new(move |_, window, cx| {
        if body_submit.read(cx).submitting {
            return false;
        }
        let draft = body_submit.read(cx).draft(cx);
        if let Err(err) = validate_link_editor_draft(&draft) {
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

        let group_id = draft.group_id.trim().to_string();
        let endpoints: Vec<GroupEndpoint> = draft
            .endpoints
            .iter()
            .map(EndpointDraft::to_group_endpoint)
            .collect();
        let only_scheduled = draft.only_scheduled;
        let include_completed = draft.include_completed;
        let dialog_id_done = dialog_id_for_ok.clone();
        let workspace_weak = workspace_for_ok.clone();
        let paths = paths_for_ok.clone();
        let orig_eps = orig_eps_for_ok.clone();
        let removed_endpoint = orig_eps.len() > endpoints.len();
        let is_edit_save = draft.is_edit;

        let (rx, _handle) = runtime_for_ok.spawn_blocking(move || {
            persist_link_save(
                &paths,
                is_edit_save,
                group_id,
                endpoints,
                only_scheduled,
                include_completed,
                &orig_eps,
            )
        });

        let body_done = body_submit.downgrade();
        window
            .spawn(cx, async move |cx| {
                let outcome = rx.recv().await;
                let _ = cx.update(|window, cx| match outcome {
                    Ok(Ok(LinkSaveOutcome::Saved(saved))) => {
                        let _ = body_done.update(cx, |state, cx| {
                            state.submitting = false;
                            cx.notify();
                        });
                        close_dialog_by_slot(&dialog_id_done, window, cx);
                        let saved_id = saved.group.id.clone();
                        let mut msg = if is_edit_save {
                            if saved.full_sync_reset && removed_endpoint {
                                format!("Saved sync link '{saved_id}' (local sync state cleared).")
                            } else if saved.full_sync_reset {
                                format!(
                                    "Saved sync link '{saved_id}' (full-sync watermark reset)."
                                )
                            } else {
                                format!("Saved sync link '{saved_id}'.")
                            }
                        } else {
                            format!("Created sync link '{saved_id}'.")
                        };
                        if let Some(warning) = saved.warning {
                            msg.push_str(&format!(" Warning: {warning}"));
                        }
                        if let Some(ws) = workspace_weak.upgrade() {
                            ws.update(cx, |view, cx| {
                                view.notify_config_changed(msg, window, cx);
                                if !is_edit_save {
                                    view.open_route(
                                        Route::Link {
                                            group_id: saved_id.clone(),
                                        },
                                        cx,
                                    );
                                }
                                view.request_full_refresh(cx);
                                view.reload_active_link_tasks(cx);
                            });
                        }
                    }
                    Ok(Ok(LinkSaveOutcome::SavedWithoutFullSyncReset {
                        outcome: saved,
                        reset_error,
                    })) => {
                        let saved_id = saved.group.id.clone();
                        let action_label = if removed_endpoint {
                            "local sync state cleanup"
                        } else {
                            "full-sync reset"
                        };
                        let mut msg =
                            format!("Saved sync link '{saved_id}', but {action_label} failed.");
                        if let Some(warning) = saved.warning {
                            msg.push_str(&format!(" Warning: {warning}"));
                        }
                        let detail = format!(
                            "Config was saved for '{saved_id}', but {action_label} failed: {reset_error}. Retry Save changes to re-run it."
                        );
                        let updated = body_done
                            .update(cx, |state, cx| {
                                state.submitting = false;
                                state.error = Some(detail.clone());
                                cx.notify();
                            })
                            .is_ok();
                        if let Some(ws) = workspace_weak.upgrade() {
                            ws.update(cx, |view, cx| {
                                view.notify_config_changed(msg, window, cx);
                                view.request_full_refresh(cx);
                                view.reload_active_link_tasks(cx);
                            });
                        }
                        if !updated {
                            window.push_notification(Notification::error(detail), cx);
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
                                Notification::error(format!("Failed to save sync link: {detail}")),
                                cx,
                            );
                        }
                    }
                    Err(_) => {
                        let detail = "Sync link save task terminated unexpectedly.";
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
            "link-editor-cancel",
            "link-editor-confirm",
            ButtonVariant::Primary,
            move |state| {
                let label = if state.submitting {
                    if is_edit { "Saving…" } else { "Creating…" }
                } else {
                    ok_label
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

    let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
        let on_ok = on_ok.clone();
        dialog
            .width(px(560.))
            .overlay_closable(false)
            .title(title.clone())
            .child(body_for_render.clone())
            .footer(footer_for_render.clone())
            .on_ok(move |ev, window, cx| on_ok(ev, window, cx))
    });
    dialog_id_slot.set(Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tasktwine_core::config::{AppConfig, GroupEndpoint, SyncGroupConfig};
    use tasktwine_core::provider::ProviderKind;
    use tasktwine_service::paths::AppPaths;

    use super::{
        EndpointDraft, LinkEditorDraft, LinkSaveOutcome, endpoints_changed, persist_link_save,
        suggest_link_group_id, validate_link_editor_draft,
    };

    fn google_ep(account: &str, list: &str) -> EndpointDraft {
        EndpointDraft {
            provider: ProviderKind::Google,
            account: Some(account.to_string()),
            list: list.to_string(),
            create_new_apple_list: false,
        }
    }

    fn apple_ep(list: &str) -> EndpointDraft {
        EndpointDraft {
            provider: ProviderKind::Apple,
            account: None,
            list: list.to_string(),
            create_new_apple_list: false,
        }
    }

    fn existing_group() -> SyncGroupConfig {
        SyncGroupConfig {
            id: "personal".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("personal".to_string()),
                    list: "~default".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "Personal".to_string(),
                },
            ],
        }
    }

    #[test]
    fn validate_link_editor_draft_checks_endpoint_count_duplicates_and_group_id() {
        let valid = LinkEditorDraft {
            is_edit: false,
            group_id: "work".to_string(),
            original_group_id: None,
            existing_groups: vec![existing_group()],
            endpoints: vec![google_ep("work", "~default"), apple_ep("Work")],
            only_scheduled: false,
            include_completed: true,
        };
        assert!(validate_link_editor_draft(&valid).is_ok());

        let mut too_few = valid.clone();
        too_few.endpoints = vec![google_ep("work", "~default")];
        assert!(validate_link_editor_draft(&too_few).is_err());

        let mut empty_group_id = valid.clone();
        empty_group_id.group_id = "   ".to_string();
        assert!(validate_link_editor_draft(&empty_group_id).is_err());

        let mut bad_group_id = valid.clone();
        bad_group_id.group_id = "Work Link!".to_string();
        assert!(validate_link_editor_draft(&bad_group_id).is_err());

        let mut duplicate_group_id = valid.clone();
        duplicate_group_id.group_id = "personal".to_string();
        assert!(validate_link_editor_draft(&duplicate_group_id).is_err());

        let mut duplicate_endpoint = valid.clone();
        duplicate_endpoint.endpoints =
            vec![google_ep("work", "Inbox"), google_ep("work", " Inbox ")];
        assert!(validate_link_editor_draft(&duplicate_endpoint).is_err());

        let mut conflicts_other = valid.clone();
        conflicts_other.endpoints = vec![google_ep("personal", "~default"), apple_ep("Work")];
        assert!(validate_link_editor_draft(&conflicts_other).is_err());

        let mut empty_list = valid.clone();
        empty_list.endpoints = vec![google_ep("work", ""), apple_ep("Work")];
        assert!(validate_link_editor_draft(&empty_list).is_err());

        let edit_self = LinkEditorDraft {
            is_edit: true,
            group_id: "personal".to_string(),
            original_group_id: Some("personal".to_string()),
            existing_groups: vec![existing_group()],
            endpoints: vec![google_ep("personal", "~default"), apple_ep("Personal")],
            only_scheduled: true,
            include_completed: false,
        };
        assert!(validate_link_editor_draft(&edit_self).is_ok());

        let suggested = suggest_link_group_id(
            &[existing_group()],
            &[google_ep("work", "My Tasks"), apple_ep("Work")],
        );
        assert_eq!(suggested, "my-tasks-work");
    }

    #[test]
    fn endpoints_changed_detects_add_remove_or_rename_ignoring_order() {
        let a = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("personal".to_string()),
            list: "~default".to_string(),
        };
        let b = GroupEndpoint {
            provider: ProviderKind::Apple,
            account: None,
            list: "Personal".to_string(),
        };
        let c = GroupEndpoint {
            provider: ProviderKind::Apple,
            account: None,
            list: "Shared".to_string(),
        };
        assert!(!endpoints_changed(
            &[a.clone(), b.clone()],
            &[b.clone(), a.clone()]
        ));
        assert!(endpoints_changed(
            &[a.clone(), b.clone()],
            &[a.clone(), c.clone()]
        ));
        assert!(endpoints_changed(&[a.clone(), b.clone()], &[a, b, c]));
    }

    #[test]
    fn persist_link_save_reports_partial_failure_when_full_sync_reset_fails() {
        let root = std::env::temp_dir().join(format!(
            "tasktwine-gui-link-save-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = root.join("data");
        let state_db_path = data_dir.join("state.sqlite3");
        // Make state_db_path a directory so StateStore::open fails after config.toml is saved.
        fs::create_dir_all(&state_db_path).unwrap();
        let paths = AppPaths {
            config_path: root.join("config.toml"),
            state_db_path,
            log_dir: root.join("logs"),
            sync_lock_path: data_dir.join("sync.lock"),
            data_dir,
        };

        let original = existing_group();
        let mut config = AppConfig::empty();
        config.groups.push(original.clone());
        config.save_to_path(&paths.config_path).unwrap();

        let updated_endpoints = vec![
            GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some("personal".to_string()),
                list: "~default".to_string(),
            },
            GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: "Renamed".to_string(),
            },
        ];

        let outcome = persist_link_save(
            &paths,
            true,
            original.id.clone(),
            updated_endpoints.clone(),
            original.only_scheduled,
            original.include_completed,
            &original.endpoints,
        )
        .unwrap();

        match outcome {
            LinkSaveOutcome::SavedWithoutFullSyncReset {
                outcome,
                reset_error,
            } => {
                assert_eq!(outcome.group.endpoints, updated_endpoints);
                assert!(!reset_error.is_empty());
            }
            LinkSaveOutcome::Saved(_) => {
                panic!("expected partial failure when state DB cannot be opened");
            }
        }

        let persisted = AppConfig::load_from_path(&paths.config_path).unwrap();
        assert_eq!(persisted.groups[0].endpoints, updated_endpoints);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn persist_link_save_deletes_group_state_when_endpoint_is_removed() {
        use chrono::Utc;
        use tasktwine_core::model::CanonicalTask;
        use tasktwine_core::store::{ProviderBinding, StateStore};

        let root = std::env::temp_dir().join(format!(
            "tasktwine-gui-link-remove-ep-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let state_db_path = data_dir.join("state.sqlite3");
        let paths = AppPaths {
            config_path: root.join("config.toml"),
            state_db_path: state_db_path.clone(),
            log_dir: root.join("logs"),
            sync_lock_path: data_dir.join("sync.lock"),
            data_dir,
        };

        let original = SyncGroupConfig {
            id: "trio".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("personal".to_string()),
                    list: "~default".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Google,
                    account: Some("work".to_string()),
                    list: "Work".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "Shared".to_string(),
                },
            ],
        };
        let mut config = AppConfig::empty();
        config.groups.push(original.clone());
        config.save_to_path(&paths.config_path).unwrap();

        let store = StateStore::open(&state_db_path).unwrap();
        store.ensure_group("trio").unwrap();
        let now = Utc::now();
        store
            .upsert_canonical_task(&CanonicalTask {
                id: "t1".to_string(),
                group_id: "trio".to_string(),
                title: "Task 1".to_string(),
                notes: None,
                completed: false,
                completed_at: None,
                schedule: tasktwine_core::model::TaskSchedule::Unscheduled,
                deadline_date: None,
                recurrence: None,
                starred: false,
                priority: None,
                parent_id: None,
                position: None,
                modified_at: Some(now),
                deleted_at: None,
            })
            .unwrap();
        store
            .upsert_binding(&ProviderBinding {
                group_id: "trio".to_string(),
                canonical_id: "t1".to_string(),
                provider_id: "apple".to_string(),
                list_id: "apple-list-1".to_string(),
                remote_task_id: "rem-1".to_string(),
                remote_parent_id: None,
                content_hash: None,
                remote_modified_at: None,
                last_synced_at: Some(now),
            })
            .unwrap();

        let remaining_endpoints = original.endpoints[..2].to_vec();
        let outcome = persist_link_save(
            &paths,
            true,
            "trio".to_string(),
            remaining_endpoints.clone(),
            original.only_scheduled,
            original.include_completed,
            &original.endpoints,
        )
        .unwrap();
        assert!(matches!(outcome, LinkSaveOutcome::Saved(_)));
        assert!(store.get_group_state("trio").unwrap().is_none());
        assert!(store.list_bindings_for_group("trio").unwrap().is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
