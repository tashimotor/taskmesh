//! Three-way merge synchronization engine coordinating providers and SQLite state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::config::{
    AppConfig, ConflictPolicy, DEFAULT_GOOGLE_LIST, DeletePolicy, GroupEndpoint, SyncGroupConfig,
};
use crate::error::{Result, TaskTwineError};
use crate::model::{
    CanonicalTask, GroupSyncReport, RecurrenceRule, RemoteList, RemoteTask, SyncEvent, SyncReport,
    TaskSchedule, TriggerKind,
};
use crate::provider::{FetchScope, ProviderCapabilities, ProviderKind, TaskProvider};
use crate::store::{GroupState, ProviderBinding, StateStore, SyncRunRecord};

const BROADCAST_CAPACITY: usize = 256;
const INCREMENTAL_OVERLAP_MINUTES: i64 = 5;
const DEFAULT_INCREMENTAL_LOOKBACK_HOURS: i64 = 24;
const RATIO_GUARD_MIN_GROUP_SIZE: usize = 10;

type EndpointKey = (String, String);
type BindingsByCanonical = HashMap<String, HashMap<EndpointKey, ProviderBinding>>;
type DeletedEndpoint = (usize, EndpointKey, Option<DateTime<Utc>>);

/// Runtime options controlling a synchronization cycle.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub force_full: bool,
    pub dry_run: bool,
    pub allow_mass_delete: bool,
    pub trigger: TriggerKind,
    pub group_filter: Option<String>,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            force_full: false,
            dry_run: false,
            allow_mass_delete: false,
            trigger: TriggerKind::Manual,
            group_filter: None,
        }
    }
}

/// Coordinates bidirectional 3-way merge synchronization across configured task providers.
pub struct SyncEngine {
    config: AppConfig,
    store: StateStore,
    providers: HashMap<String, Arc<dyn TaskProvider>>,
    event_tx: broadcast::Sender<SyncEvent>,
}

impl SyncEngine {
    /// Creates a new sync engine using the supplied configuration, state store, and providers.
    pub fn new(
        config: AppConfig,
        store: StateStore,
        providers: HashMap<String, Arc<dyn TaskProvider>>,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            config,
            store,
            providers,
            event_tx,
        }
    }

    /// Subscribes to live [`SyncEvent`] notifications emitted during sync runs.
    pub fn subscribe(&self) -> broadcast::Receiver<SyncEvent> {
        self.event_tx.subscribe()
    }

    /// Runs a synchronization cycle across all configured groups or the filtered group.
    pub async fn sync(&self, options: SyncOptions) -> Result<SyncReport> {
        let started_at = Utc::now();
        let selected_groups: Vec<&SyncGroupConfig> = match options.group_filter.as_deref() {
            Some(filter) => {
                let matched: Vec<_> = self
                    .config
                    .groups
                    .iter()
                    .filter(|g| g.id == filter)
                    .collect();
                if matched.is_empty() {
                    return Err(TaskTwineError::NotFound(format!("sync group '{filter}'")));
                }
                matched
            }
            None => self.config.groups.iter().collect(),
        };

        let mut elicitation_blocked_providers = HashSet::new();
        let mut group_reports = Vec::with_capacity(selected_groups.len());

        for group in selected_groups {
            match self
                .sync_single_group(group, &options, &mut elicitation_blocked_providers)
                .await
            {
                Ok(report) => group_reports.push(report),
                Err(err) => {
                    let finished_at = Utc::now();
                    if !options.dry_run {
                        let partial = SyncReport::from_groups(
                            options.trigger,
                            started_at,
                            finished_at,
                            options.dry_run,
                            group_reports,
                        );
                        let record =
                            SyncRunRecord::from_report(&partial, false, Some(err.to_string()));
                        let _ = self.store.record_sync_run(&record);
                    }
                    self.broadcast(SyncEvent::RunFinished {
                        trigger: options.trigger,
                        group_id: group.id.clone(),
                        success: false,
                    });
                    return Err(err);
                }
            }
        }

        let finished_at = Utc::now();
        let report = SyncReport::from_groups(
            options.trigger,
            started_at,
            finished_at,
            options.dry_run,
            group_reports,
        );
        if !options.dry_run {
            let record = SyncRunRecord::from_report(&report, true, None);
            self.store.record_sync_run(&record)?;
        }
        Ok(report)
    }

    /// Runs a synchronization cycle for a single group by ID.
    pub async fn sync_group(
        &self,
        group_id: &str,
        options: SyncOptions,
    ) -> Result<GroupSyncReport> {
        let mut opts = options;
        opts.group_filter = Some(group_id.to_string());
        let report = self.sync(opts).await?;
        report
            .groups
            .into_iter()
            .next()
            .ok_or_else(|| TaskTwineError::NotFound(format!("sync group '{group_id}'")))
    }

    fn broadcast(&self, event: SyncEvent) {
        let _ = self.event_tx.send(event);
    }

    fn emit(&self, report: &mut GroupSyncReport, event: SyncEvent) {
        report.events.push(event.clone());
        self.broadcast(event);
    }

    async fn sync_single_group(
        &self,
        group: &SyncGroupConfig,
        options: &SyncOptions,
        elicitation_blocked_providers: &mut HashSet<String>,
    ) -> Result<GroupSyncReport> {
        let started_group_at = Utc::now();
        let mut report = GroupSyncReport {
            group_id: group.id.clone(),
            ..Default::default()
        };
        self.emit(
            &mut report,
            SyncEvent::RunStarted {
                trigger: options.trigger,
                group_id: group.id.clone(),
            },
        );

        let group_state = if options.dry_run {
            self.store.get_group_state(&group.id)?
        } else {
            Some(self.store.ensure_group(&group.id)?)
        };

        let is_full = options.force_full
            || group_state
                .as_ref()
                .and_then(|s| s.last_full_sync_at)
                .is_none();

        let completed_since = group_state
            .as_ref()
            .and_then(|s| s.last_incremental_sync_at)
            .map(|ts| ts - Duration::minutes(INCREMENTAL_OVERLAP_MINUTES))
            .unwrap_or_else(|| {
                started_group_at - Duration::hours(DEFAULT_INCREMENTAL_LOOKBACK_HOURS)
            });

        let scope = if is_full {
            FetchScope::Full
        } else {
            FetchScope::Incremental { completed_since }
        };

        let existing_canonical = self.store.list_canonical_tasks(&group.id, true)?;
        let mut active_group_size = existing_canonical
            .iter()
            .filter(|t| t.deleted_at.is_none())
            .count();
        let mut canonical_map: BTreeMap<String, CanonicalTask> = existing_canonical
            .into_iter()
            .map(|t| (t.id.clone(), t))
            .collect();

        let existing_bindings = self.store.list_bindings_for_group(&group.id)?;
        let mut bindings_by_canonical: BindingsByCanonical = HashMap::new();
        let mut remote_to_canonical: HashMap<(String, String, String), String> = HashMap::new();
        for binding in existing_bindings {
            remote_to_canonical.insert(
                (
                    binding.provider_id.clone(),
                    binding.list_id.clone(),
                    binding.remote_task_id.clone(),
                ),
                binding.canonical_id.clone(),
            );
            bindings_by_canonical
                .entry(binding.canonical_id.clone())
                .or_default()
                .insert(
                    (binding.provider_id.clone(), binding.list_id.clone()),
                    binding,
                );
        }

        let endpoints = self
            .fetch_endpoints(
                group,
                options.dry_run,
                is_full,
                scope,
                &canonical_map,
                &bindings_by_canonical,
                &mut report,
            )
            .await?;

        let mut canonical_to_persist = BTreeSet::new();
        let mut bindings_to_upsert = Vec::new();
        let mut stale_bindings_to_delete: Vec<(String, String, String)> = Vec::new();
        let mut local_tombstones: Vec<(String, Vec<EndpointKey>)> = Vec::new();
        let mut stale_tombstoned_ids = HashSet::new();
        let mut planned_writes = Vec::new();
        let mut planned_deletes = Vec::new();
        let mut target_remote_ids: HashMap<(usize, String), String> = HashMap::new();
        let mut delete_cleanup: HashMap<String, (Vec<EndpointKey>, usize)> = HashMap::new();
        let mut newly_created_ids = HashSet::new();

        // Detach bindings whose recorded list_id no longer matches the resolved container.
        let active_ep_keys: HashSet<EndpointKey> = endpoints
            .iter()
            .filter(|ep| ep.list_exists)
            .map(|ep| (ep.provider_id.clone(), ep.list_id.clone()))
            .collect();
        let mut detached_by_ep: BTreeMap<usize, Vec<(String, Option<String>)>> = BTreeMap::new();
        let active_ids_snapshot: Vec<String> = canonical_map
            .values()
            .filter(|t| t.deleted_at.is_none())
            .map(|t| t.id.clone())
            .collect();
        for canonical_id in active_ids_snapshot {
            let mut detached_any = false;
            let (stale_bindings, unbound_by_provider) = {
                let Some(task_bindings) = bindings_by_canonical.get(&canonical_id) else {
                    continue;
                };
                let mut unbound: HashMap<String, Vec<(usize, String)>> = HashMap::new();
                for ep in &endpoints {
                    if ep.list_exists
                        && !task_bindings
                            .contains_key(&(ep.provider_id.clone(), ep.list_id.clone()))
                    {
                        unbound
                            .entry(ep.provider_id.clone())
                            .or_default()
                            .push((ep.index, ep.list_id.clone()));
                    }
                }
                let mut stale: Vec<ProviderBinding> = task_bindings
                    .values()
                    .filter(|b| {
                        !active_ep_keys.contains(&(b.provider_id.clone(), b.list_id.clone()))
                            && unbound.contains_key(&b.provider_id)
                    })
                    .cloned()
                    .collect();
                stale.sort_by(|a, b| {
                    a.provider_id
                        .cmp(&b.provider_id)
                        .then_with(|| a.list_id.cmp(&b.list_id))
                        .then_with(|| a.remote_task_id.cmp(&b.remote_task_id))
                });
                (stale, unbound)
            };
            for binding in stale_bindings {
                detached_any = true;
                remote_to_canonical.remove(&(
                    binding.provider_id.clone(),
                    binding.list_id.clone(),
                    binding.remote_task_id.clone(),
                ));
                if let Some(map) = bindings_by_canonical.get_mut(&canonical_id) {
                    map.remove(&(binding.provider_id.clone(), binding.list_id.clone()));
                }
                stale_bindings_to_delete.push((
                    canonical_id.clone(),
                    binding.provider_id.clone(),
                    binding.list_id.clone(),
                ));
                let replacement_eps = unbound_by_provider
                    .get(&binding.provider_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let message = if let [(ep_idx, new_list_id)] = replacement_eps {
                    detached_by_ep
                        .entry(*ep_idx)
                        .or_default()
                        .push((canonical_id.clone(), binding.content_hash));
                    format!(
                        "detached stale binding for task '{}' on provider '{}': list changed from '{}' to '{}'",
                        canonical_id, binding.provider_id, binding.list_id, new_list_id
                    )
                } else {
                    let list_ids: Vec<&str> = replacement_eps
                        .iter()
                        .map(|(_, lid)| lid.as_str())
                        .collect();
                    format!(
                        "detached stale binding for task '{}' on provider '{}': list changed from '{}' to [{}]",
                        canonical_id,
                        binding.provider_id,
                        binding.list_id,
                        list_ids.join(", ")
                    )
                };
                report.warnings.push(message.clone());
                self.emit(
                    &mut report,
                    SyncEvent::Warning {
                        group_id: group.id.clone(),
                        message,
                    },
                );
            }
            if detached_any {
                let remaining = bindings_by_canonical
                    .get(&canonical_id)
                    .map_or(0, HashMap::len);
                if remaining == 0 {
                    stale_tombstoned_ids.insert(canonical_id.clone());
                    local_tombstones.push((canonical_id, Vec::new()));
                    active_group_size = active_group_size.saturating_sub(1);
                }
            }
        }

        // Rebind unlinked tasks from a replacement list back to active tasks detached above
        // when they share the same deduplication key.
        rebind_detached_unlinked(
            group,
            &endpoints,
            &canonical_map,
            &stale_tombstoned_ids,
            &detached_by_ep,
            &mut bindings_by_canonical,
            &mut remote_to_canonical,
        );

        // Rebind unlinked tasks on newly added endpoints to existing unbound active canonical
        // tasks sharing the same deduplication key.
        rebind_unbound_existing_canonical(
            group,
            &endpoints,
            &canonical_map,
            &stale_tombstoned_ids,
            &mut bindings_by_canonical,
            &mut remote_to_canonical,
        );

        // Pass 1: discover unlinked tasks and pair matching entries across endpoints before
        // resolving parent IDs so subtasks created in the same cycle link cleanly.
        let unlinked_groups = discover_unlinked_groups(group, &endpoints, &mut remote_to_canonical);

        // Pass 2a: materialize canonical records for newly discovered tasks so cycle detection
        // and parent resolution see the full active task graph.
        let mut materialized_new: Vec<(String, Vec<(usize, RemoteTask)>)> =
            Vec::with_capacity(unlinked_groups.len());
        for (canonical_id, matched) in unlinked_groups {
            newly_created_ids.insert(canonical_id.clone());
            let mut canonical = blank_canonical(&canonical_id, &group.id);
            let mut ordered = matched.clone();
            ordered.sort_by_key(|(ep_idx, _)| merge_priority_key(&endpoints[*ep_idx]));
            let is_dedup = ordered.len() > 1;
            for (ep_idx, rt) in &ordered {
                let ep = &endpoints[*ep_idx];
                let resolved_parent =
                    resolve_parent_id(ep, rt.remote_parent_id.as_deref(), &remote_to_canonical);
                if is_dedup {
                    merge_dedup_into_canonical(
                        &mut canonical,
                        rt,
                        resolved_parent,
                        ep.caps,
                        ep.kind,
                    );
                } else {
                    merge_remote_into_canonical(
                        &mut canonical,
                        rt,
                        resolved_parent,
                        ep.caps,
                        ep.kind,
                    );
                }
            }
            canonical_to_persist.insert(canonical_id.clone());
            canonical_map.insert(canonical_id.clone(), canonical);
            materialized_new.push((canonical_id, matched));
        }

        let broken_cycle_edges = find_cycle_breaking_nodes(&canonical_map, &stale_tombstoned_ids);

        // Pass 2b: plan bindings and writes for newly discovered tasks.
        for (canonical_id, matched) in materialized_new {
            let canonical = canonical_map
                .get(&canonical_id)
                .expect("materialized canonical task must exist");
            let in_cycle_break = broken_cycle_edges.contains(&canonical_id);
            let matched_by_ep: HashMap<usize, &RemoteTask> =
                matched.iter().map(|(idx, rt)| (*idx, rt)).collect();
            for ep in &endpoints {
                if let Some(rt) = matched_by_ep.get(&ep.index) {
                    target_remote_ids
                        .insert((ep.index, canonical_id.clone()), rt.remote_id.clone());
                    let resolved_parent =
                        resolve_parent_id(ep, rt.remote_parent_id.as_deref(), &remote_to_canonical);
                    let observed_hash =
                        observed_projection_hash(rt, resolved_parent.as_deref(), ep);
                    let expected_parent = if ep.caps.subtasks_read && ep.caps.subtasks_write {
                        if in_cycle_break {
                            resolved_parent.as_deref()
                        } else {
                            canonical.parent_id.as_deref()
                        }
                    } else {
                        resolved_parent.as_deref()
                    };
                    let expected_hash = expected_projection_hash(
                        canonical,
                        rt.recurrence.as_ref(),
                        expected_parent,
                        ep,
                        canonical.completed,
                    );
                    if observed_hash == expected_hash {
                        bindings_to_upsert.push(ProviderBinding {
                            group_id: group.id.clone(),
                            canonical_id: canonical_id.clone(),
                            provider_id: ep.provider_id.clone(),
                            list_id: ep.list_id.clone(),
                            remote_task_id: rt.remote_id.clone(),
                            remote_parent_id: rt.remote_parent_id.clone(),
                            content_hash: Some(expected_hash),
                            remote_modified_at: rt.modified_at,
                            last_synced_at: Some(Utc::now()),
                        });
                    } else {
                        bindings_to_upsert.push(ProviderBinding {
                            group_id: group.id.clone(),
                            canonical_id: canonical_id.clone(),
                            provider_id: ep.provider_id.clone(),
                            list_id: ep.list_id.clone(),
                            remote_task_id: rt.remote_id.clone(),
                            remote_parent_id: rt.remote_parent_id.clone(),
                            content_hash: Some(observed_hash),
                            remote_modified_at: rt.modified_at,
                            last_synced_at: Some(Utc::now()),
                        });
                        planned_writes.push(PlannedWrite {
                            canonical_id: canonical_id.clone(),
                            endpoint_idx: ep.index,
                            op: WriteOp::Update {
                                remote_task_id: rt.remote_id.clone(),
                                prev_remote: Box::new((*rt).clone()),
                                prev_resolved_parent: resolved_parent,
                            },
                        });
                    }
                } else {
                    planned_writes.push(PlannedWrite {
                        canonical_id: canonical_id.clone(),
                        endpoint_idx: ep.index,
                        op: WriteOp::Create,
                    });
                }
            }
        }

        // Pass 3: reconcile existing active canonical records.
        let existing_active_ids: Vec<String> = canonical_map
            .values()
            .filter(|t| {
                t.deleted_at.is_none()
                    && !newly_created_ids.contains(&t.id)
                    && !stale_tombstoned_ids.contains(&t.id)
            })
            .map(|t| t.id.clone())
            .collect();

        for canonical_id in existing_active_ids {
            let mut canonical = canonical_map
                .get(&canonical_id)
                .cloned()
                .expect("canonical ID must exist");
            let task_bindings = bindings_by_canonical.get(&canonical_id);

            let mut present: Vec<PresentEndpoint> = Vec::new();
            let mut deleted: Vec<DeletedEndpoint> = Vec::new();
            let mut unbound: Vec<usize> = Vec::new();
            let mut deferred_completed: Vec<(usize, ProviderBinding)> = Vec::new();
            let mut unavailable_count = 0usize;

            for ep in &endpoints {
                let ep_key = (ep.provider_id.clone(), ep.list_id.clone());
                let binding = task_bindings.and_then(|m| m.get(&ep_key));
                match binding {
                    Some(_) if !ep.list_exists => {
                        unavailable_count += 1;
                    }
                    Some(b) => match ep.observed.get(&b.remote_task_id) {
                        Some(RemoteOutcome::Present(rt)) => {
                            target_remote_ids
                                .insert((ep.index, canonical_id.clone()), rt.remote_id.clone());
                            let resolved_parent = resolve_parent_id(
                                ep,
                                rt.remote_parent_id.as_deref(),
                                &remote_to_canonical,
                            );
                            let observed_hash =
                                observed_projection_hash(rt, resolved_parent.as_deref(), ep);
                            let changed = b.content_hash.as_deref() != Some(observed_hash.as_str());
                            present.push(PresentEndpoint {
                                ep_idx: ep.index,
                                remote: rt.as_ref().clone(),
                                resolved_parent,
                                observed_hash,
                                changed,
                                prev_binding_hash: b.content_hash.clone(),
                                prev_binding_modified_at: b.remote_modified_at,
                                force_binding_upsert: b.last_synced_at.is_none(),
                            });
                        }
                        Some(RemoteOutcome::Deleted { modified_at }) => {
                            deleted.push((
                                ep.index,
                                (b.provider_id.clone(), b.list_id.clone()),
                                *modified_at,
                            ));
                        }
                        None => {
                            // Keep completed parent IDs available so open subtasks can still link to them.
                            target_remote_ids
                                .insert((ep.index, canonical_id.clone()), b.remote_task_id.clone());
                            deferred_completed.push((ep.index, b.clone()));
                        }
                    },
                    None if !ep.list_exists
                        && task_bindings.is_some_and(|m| {
                            m.keys()
                                .any(|key| key.0 == ep.provider_id && !active_ep_keys.contains(key))
                        }) =>
                    {
                        unavailable_count += 1;
                    }
                    None => {
                        unbound.push(ep.index);
                    }
                }
            }

            if !deferred_completed.is_empty()
                && (!deleted.is_empty() || present.iter().any(|p| p.changed))
            {
                for (ep_idx, b) in deferred_completed {
                    let ep = &endpoints[ep_idx];
                    match lookup_remote_task(ep.provider.as_ref(), &ep.list_id, &b.remote_task_id)
                        .await?
                    {
                        RemoteOutcome::Present(rt) => {
                            target_remote_ids
                                .insert((ep.index, canonical_id.clone()), rt.remote_id.clone());
                            let resolved_parent = resolve_parent_id(
                                ep,
                                rt.remote_parent_id.as_deref(),
                                &remote_to_canonical,
                            );
                            let observed_hash =
                                observed_projection_hash(&rt, resolved_parent.as_deref(), ep);
                            let changed = b.content_hash.as_deref() != Some(observed_hash.as_str());
                            present.push(PresentEndpoint {
                                ep_idx: ep.index,
                                remote: *rt,
                                resolved_parent,
                                observed_hash,
                                changed,
                                prev_binding_hash: b.content_hash.clone(),
                                prev_binding_modified_at: b.remote_modified_at,
                                force_binding_upsert: b.last_synced_at.is_none(),
                            });
                        }
                        RemoteOutcome::Deleted { modified_at } => {
                            deleted.push((
                                ep.index,
                                (b.provider_id.clone(), b.list_id.clone()),
                                modified_at,
                            ));
                        }
                    }
                }
            }

            let changed_present: Vec<&PresentEndpoint> =
                present.iter().filter(|p| p.changed).collect();

            if !deleted.is_empty() && !changed_present.is_empty() {
                report.conflicts += 1;
                let (edit_wins, winner_provider_id, delete_overridden) = resolve_delete_vs_edit(
                    self.config.sync.conflict_policy,
                    self.config.sync.delete_policy,
                    &endpoints,
                    &present,
                    &changed_present,
                    &deleted,
                );
                if delete_overridden {
                    let message = format!(
                        "deletion conflict for task '{}' resolved in favor of live edit '{}' because delete policy or capability blocks deletion",
                        canonical_id, winner_provider_id
                    );
                    report.warnings.push(message.clone());
                    self.emit(
                        &mut report,
                        SyncEvent::Warning {
                            group_id: group.id.clone(),
                            message,
                        },
                    );
                }
                self.emit(
                    &mut report,
                    SyncEvent::ConflictResolved {
                        group_id: group.id.clone(),
                        canonical_id: canonical_id.clone(),
                        winner_provider_id,
                    },
                );
                if edit_wins {
                    apply_changed_merges(
                        &mut canonical,
                        &endpoints,
                        &changed_present,
                        self.config.sync.conflict_policy,
                    );
                    canonical_to_persist.insert(canonical_id.clone());
                    queue_present_and_unbound_writes(
                        &group.id,
                        &canonical,
                        &endpoints,
                        &present,
                        &unbound,
                        &broken_cycle_edges,
                        &mut bindings_to_upsert,
                        &mut planned_writes,
                    );
                    for (del_ep_idx, _, _) in &deleted {
                        planned_writes.push(PlannedWrite {
                            canonical_id: canonical_id.clone(),
                            endpoint_idx: *del_ep_idx,
                            op: WriteOp::Create,
                        });
                    }
                    canonical_map.insert(canonical_id, canonical);
                    continue;
                }
                // Delete won the conflict; fall through to delete handling.
            }

            if !deleted.is_empty() {
                if present.is_empty() && unavailable_count == 0 {
                    let del_endpoints: Vec<EndpointKey> =
                        deleted.into_iter().map(|(_, ep_key, _)| ep_key).collect();
                    local_tombstones.push((canonical_id, del_endpoints));
                    continue;
                }

                let deleting_endpoints: Vec<EndpointKey> = deleted
                    .iter()
                    .map(|(_, ep_key, _)| ep_key.clone())
                    .collect();
                let mut scheduled_for_canonical = 0usize;
                for pe in &present {
                    let target_ep = &endpoints[pe.ep_idx];
                    let allowed_by_policy = deleted.iter().any(|(src_idx, _, _)| {
                        delete_allowed(
                            self.config.sync.delete_policy,
                            endpoints[*src_idx].kind,
                            target_ep.kind,
                        )
                    });
                    if !allowed_by_policy {
                        report.skipped += 1;
                        continue;
                    }
                    if !target_ep.caps.delete {
                        report.skipped += 1;
                        let message = format!(
                            "provider '{}' does not support deletion for task '{}'",
                            target_ep.provider_id, canonical_id
                        );
                        report.warnings.push(message.clone());
                        self.emit(
                            &mut report,
                            SyncEvent::Warning {
                                group_id: group.id.clone(),
                                message,
                            },
                        );
                        continue;
                    }
                    planned_deletes.push(PlannedDelete {
                        canonical_id: canonical_id.clone(),
                        target_idx: pe.ep_idx,
                        remote_task_id: pe.remote.remote_id.clone(),
                    });
                    scheduled_for_canonical += 1;
                }

                if scheduled_for_canonical == present.len()
                    && unavailable_count == 0
                    && scheduled_for_canonical > 0
                {
                    delete_cleanup
                        .insert(canonical_id, (deleting_endpoints, scheduled_for_canonical));
                }
                continue;
            }

            if !changed_present.is_empty() {
                if changed_present.len() >= 2 {
                    report.conflicts += 1;
                    let winner = pick_edit_winner(
                        self.config.sync.conflict_policy,
                        &endpoints,
                        &changed_present,
                    );
                    self.emit(
                        &mut report,
                        SyncEvent::ConflictResolved {
                            group_id: group.id.clone(),
                            canonical_id: canonical_id.clone(),
                            winner_provider_id: endpoints[winner.ep_idx].provider_id.clone(),
                        },
                    );
                }
                apply_changed_merges(
                    &mut canonical,
                    &endpoints,
                    &changed_present,
                    self.config.sync.conflict_policy,
                );
                canonical_to_persist.insert(canonical_id.clone());
            }

            queue_present_and_unbound_writes(
                &group.id,
                &canonical,
                &endpoints,
                &present,
                &unbound,
                &broken_cycle_edges,
                &mut bindings_to_upsert,
                &mut planned_writes,
            );
            canonical_map.insert(canonical_id, canonical);
        }

        // Pass 3.5: prevent duplicate recurring tasks when either provider rolls over occurrences.
        let planned_writes = resolve_recurring_rollover_writes(
            &endpoints,
            &canonical_map,
            &bindings_by_canonical,
            &local_tombstones,
            &planned_deletes,
            planned_writes,
        );

        // Pass 4: evaluate mass-delete circuit breaker before mutating any provider or store.
        let planned_delete_count = planned_deletes.len();
        let ratio_exceeded = active_group_size >= RATIO_GUARD_MIN_GROUP_SIZE
            && (planned_delete_count as f64 / active_group_size as f64)
                > self.config.sync.max_delete_ratio;
        let count_exceeded = planned_delete_count > self.config.sync.max_deletes_per_cycle;
        let deletes_blocked = !options.allow_mass_delete && (count_exceeded || ratio_exceeded);
        if deletes_blocked {
            report.deletes_blocked = true;
            let message = TaskTwineError::MassDeleteBlocked {
                group_id: group.id.clone(),
                planned: planned_delete_count,
                group_size: active_group_size,
            }
            .to_string();
            report.warnings.push(message.clone());
            self.emit(
                &mut report,
                SyncEvent::Warning {
                    group_id: group.id.clone(),
                    message,
                },
            );
        }

        // Pass 5: persist canonical changes, detach stale bindings, and save unchanged/source bindings.
        if !options.dry_run {
            for (canonical_id, provider_id, list_id) in stale_bindings_to_delete {
                self.store
                    .delete_binding(&canonical_id, &provider_id, &list_id)?;
            }
            for id in &canonical_to_persist {
                self.store.upsert_canonical_task(&canonical_map[id])?;
            }
            for binding in &bindings_to_upsert {
                self.store.upsert_binding(binding)?;
            }
            let now = Utc::now();
            for (canonical_id, del_endpoints) in local_tombstones {
                for (pid, lid) in del_endpoints {
                    self.store.delete_binding(&canonical_id, &pid, &lid)?;
                }
                if let Some(task) = canonical_map.get_mut(&canonical_id) {
                    task.deleted_at = Some(now);
                    self.store.upsert_canonical_task(task)?;
                }
            }
        }

        // Pass 6: execute creates and updates per endpoint in cycle-safe topological order.
        self.execute_writes(
            group,
            options.dry_run,
            &endpoints,
            &canonical_map,
            &broken_cycle_edges,
            planned_writes,
            &mut target_remote_ids,
            &mut remote_to_canonical,
            &mut report,
        )
        .await?;

        // Pass 7: execute allowed deletes with elicitation containment.
        if !deletes_blocked {
            self.execute_deletes(
                group,
                options.dry_run,
                &endpoints,
                &mut canonical_map,
                planned_deletes,
                delete_cleanup,
                elicitation_blocked_providers,
                &mut report,
            )
            .await?;
        }

        if !options.dry_run {
            let finished_group_at = Utc::now();
            let prev = group_state.expect("group_state loaded for non-dry-run");
            let updated_state = GroupState {
                id: group.id.clone(),
                last_full_sync_at: if is_full {
                    Some(started_group_at)
                } else {
                    prev.last_full_sync_at
                },
                last_incremental_sync_at: Some(started_group_at),
                last_successful_sync_at: Some(finished_group_at),
                updated_at: finished_group_at,
            };
            self.store.update_group_state(&updated_state)?;
        }

        self.emit(
            &mut report,
            SyncEvent::RunFinished {
                trigger: options.trigger,
                group_id: group.id.clone(),
                success: true,
            },
        );
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_endpoints(
        &self,
        group: &SyncGroupConfig,
        dry_run: bool,
        is_full: bool,
        scope: FetchScope,
        canonical_map: &BTreeMap<String, CanonicalTask>,
        bindings_by_canonical: &BindingsByCanonical,
        report: &mut GroupSyncReport,
    ) -> Result<Vec<EndpointCtx>> {
        let mut endpoints = Vec::with_capacity(group.endpoints.len());

        for (index, endpoint) in group.endpoints.iter().enumerate() {
            let provider_id = endpoint.provider_instance_id();
            let provider = self.providers.get(&provider_id).cloned().ok_or_else(|| {
                TaskTwineError::Config(format!(
                    "missing provider instance '{provider_id}' required by group '{}'",
                    group.id
                ))
            })?;
            let kind = endpoint.provider;
            let caps = provider.capabilities();

            let container = resolve_container(provider.as_ref(), endpoint, dry_run).await?;
            let (list_id, list_exists) = match container {
                Some(list) => (list.id, true),
                None => {
                    let message = format!(
                        "container '{}' does not exist yet on '{}'; dry run skipped fetch and creation",
                        endpoint.list, provider_id
                    );
                    report.warnings.push(message.clone());
                    self.emit(
                        report,
                        SyncEvent::Warning {
                            group_id: group.id.clone(),
                            message,
                        },
                    );
                    (endpoint.list.clone(), false)
                }
            };

            let mut observed = HashMap::new();
            if list_exists {
                let fetched = provider.fetch_tasks(&list_id, scope).await?;
                for task in fetched {
                    let remote_id = task.remote_id.clone();
                    let outcome = if task.deleted {
                        RemoteOutcome::Deleted {
                            modified_at: task.modified_at,
                        }
                    } else {
                        RemoteOutcome::Present(Box::new(task))
                    };
                    observed.insert(remote_id, outcome);
                }

                // Collect missing bound task IDs in deterministic order before issuing lookups.
                // During incremental runs, skip already-completed canonical tasks here and look
                // them up on demand in Pass 3 only when another endpoint changed or deleted them.
                let ep_key = (provider_id.clone(), list_id.clone());
                let mut missing_remote_ids = BTreeSet::new();
                for (canonical_id, by_endpoint) in bindings_by_canonical {
                    let should_probe = canonical_map
                        .get(canonical_id)
                        .is_some_and(|t| t.deleted_at.is_none() && (is_full || !t.completed));
                    if !should_probe {
                        continue;
                    }
                    if let Some(binding) = by_endpoint.get(&ep_key)
                        && !observed.contains_key(&binding.remote_task_id)
                    {
                        missing_remote_ids.insert(binding.remote_task_id.clone());
                    }
                }

                for remote_id in missing_remote_ids {
                    if is_full {
                        observed.insert(remote_id, RemoteOutcome::Deleted { modified_at: None });
                    } else {
                        let outcome =
                            lookup_remote_task(provider.as_ref(), &list_id, &remote_id).await?;
                        observed.insert(remote_id, outcome);
                    }
                }
            }

            endpoints.push(EndpointCtx {
                index,
                provider_id,
                provider,
                kind,
                caps,
                list_id,
                list_exists,
                observed,
            });
        }

        Ok(endpoints)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_writes(
        &self,
        group: &SyncGroupConfig,
        dry_run: bool,
        endpoints: &[EndpointCtx],
        canonical_map: &BTreeMap<String, CanonicalTask>,
        broken_cycle_edges: &HashSet<String>,
        planned_writes: Vec<PlannedWrite>,
        target_remote_ids: &mut HashMap<(usize, String), String>,
        remote_to_canonical: &mut HashMap<(String, String, String), String>,
        report: &mut GroupSyncReport,
    ) -> Result<()> {
        let mut by_endpoint: BTreeMap<usize, HashMap<String, WriteOp>> = BTreeMap::new();
        for write in planned_writes {
            by_endpoint
                .entry(write.endpoint_idx)
                .or_default()
                .insert(write.canonical_id, write.op);
        }

        for (ep_idx, mut ops) in by_endpoint {
            let ep = &endpoints[ep_idx];
            let mut primary_ids = Vec::new();
            let mut rollover_ids = Vec::new();
            for (id, op) in &ops {
                if matches!(op, WriteOp::CreateOrBindRollover) {
                    rollover_ids.push(id.clone());
                } else {
                    primary_ids.push(id.clone());
                }
            }
            let ordered_ids = topological_sort(&primary_ids, canonical_map, broken_cycle_edges);

            for canonical_id in ordered_ids {
                let op = ops.remove(&canonical_id).expect("write op must exist");
                let canonical = canonical_map
                    .get(&canonical_id)
                    .expect("canonical task must exist");
                let in_cycle_break = broken_cycle_edges.contains(&canonical_id);
                let remote_parent_id = if ep.caps.subtasks_write && !in_cycle_break {
                    canonical
                        .parent_id
                        .as_deref()
                        .filter(|pid| *pid != canonical.id.as_str())
                        .and_then(|pid| target_remote_ids.get(&(ep.index, pid.to_string())))
                        .map(String::as_str)
                } else {
                    None
                };

                match op {
                    WriteOp::Create => {
                        if !dry_run {
                            let created = ep
                                .provider
                                .create_task(
                                    &ep.list_id,
                                    canonical,
                                    remote_parent_id,
                                    canonical.completed,
                                )
                                .await?;
                            let remote_task_id = created.remote_id;
                            let remote_parent = created.remote_parent_id;
                            let mut last_modified = created.modified_at;
                            target_remote_ids
                                .insert((ep.index, canonical_id.clone()), remote_task_id.clone());
                            remote_to_canonical.insert(
                                (
                                    ep.provider_id.clone(),
                                    ep.list_id.clone(),
                                    remote_task_id.clone(),
                                ),
                                canonical_id.clone(),
                            );
                            let returned_parent = resolve_parent_id(
                                ep,
                                remote_parent.as_deref(),
                                remote_to_canonical,
                            );
                            let initial_hash = expected_projection_hash(
                                canonical,
                                created.recurrence.as_ref(),
                                returned_parent.as_deref(),
                                ep,
                                created.completed,
                            );
                            // Persist the initial binding with created.completed before calling
                            // set_completed so a transient failure cannot duplicate the task or
                            // revert completion on the source endpoint on the next cycle.
                            self.store.upsert_binding(&ProviderBinding {
                                group_id: group.id.clone(),
                                canonical_id: canonical_id.clone(),
                                provider_id: ep.provider_id.clone(),
                                list_id: ep.list_id.clone(),
                                remote_task_id: remote_task_id.clone(),
                                remote_parent_id: remote_parent.clone(),
                                content_hash: Some(initial_hash),
                                remote_modified_at: last_modified,
                                last_synced_at: Some(Utc::now()),
                            })?;

                            if created.completed != canonical.completed {
                                let reopen_blocked =
                                    created.completed && !canonical.completed && !ep.caps.reopen;
                                if reopen_blocked {
                                    report.skipped += 1;
                                    let message = format!(
                                        "provider '{}' does not support reopening completed task '{}'",
                                        ep.provider_id, canonical_id
                                    );
                                    report.warnings.push(message.clone());
                                    self.emit(
                                        report,
                                        SyncEvent::Warning {
                                            group_id: group.id.clone(),
                                            message,
                                        },
                                    );
                                } else {
                                    let completed_remote = ep
                                        .provider
                                        .set_completed(
                                            &ep.list_id,
                                            &remote_task_id,
                                            canonical.completed,
                                        )
                                        .await?;
                                    last_modified = completed_remote.modified_at.or(last_modified);
                                    let final_hash = expected_projection_hash(
                                        canonical,
                                        created.recurrence.as_ref(),
                                        returned_parent.as_deref(),
                                        ep,
                                        canonical.completed,
                                    );
                                    self.store.upsert_binding(&ProviderBinding {
                                        group_id: group.id.clone(),
                                        canonical_id: canonical_id.clone(),
                                        provider_id: ep.provider_id.clone(),
                                        list_id: ep.list_id.clone(),
                                        remote_task_id,
                                        remote_parent_id: remote_parent,
                                        content_hash: Some(final_hash),
                                        remote_modified_at: last_modified,
                                        last_synced_at: Some(Utc::now()),
                                    })?;
                                }
                            }
                        }
                        report.created += 1;
                        self.emit(
                            report,
                            SyncEvent::TaskCreated {
                                group_id: group.id.clone(),
                                canonical_id,
                                provider_id: ep.provider_id.clone(),
                            },
                        );
                    }
                    WriteOp::Update {
                        remote_task_id,
                        prev_remote,
                        prev_resolved_parent,
                    } => {
                        let desired_parent = if ep.caps.subtasks_read && ep.caps.subtasks_write {
                            if in_cycle_break {
                                prev_resolved_parent.as_deref()
                            } else {
                                remote_parent_id.and(canonical.parent_id.as_deref())
                            }
                        } else {
                            prev_resolved_parent.as_deref()
                        };
                        let include_recurrence = !canonical.completed;
                        let observed_fields = observed_projection_hash_inner(
                            &prev_remote,
                            prev_resolved_parent.as_deref(),
                            ep,
                            false,
                            include_recurrence,
                        );
                        let expected_fields = expected_projection_hash_inner(
                            canonical,
                            prev_remote.recurrence.as_ref(),
                            desired_parent,
                            ep,
                            false,
                            include_recurrence,
                        );
                        let fields_differ = observed_fields != expected_fields;
                        let completion_differs = prev_remote.completed != canonical.completed;

                        if !fields_differ && !completion_differs {
                            continue;
                        }

                        let mut current_remote_id = remote_task_id;
                        let mut current_completed = prev_remote.completed;
                        let mut last_modified = prev_remote.modified_at;
                        let mut last_remote_parent = prev_remote.remote_parent_id.clone();
                        let mut last_resolved_parent = prev_resolved_parent;
                        let mut last_recurrence = prev_remote.recurrence.clone();

                        if fields_differ {
                            if !dry_run {
                                let updated = ep
                                    .provider
                                    .update_task_with_prev_recurrence(
                                        &ep.list_id,
                                        &current_remote_id,
                                        canonical,
                                        prev_remote.recurrence.as_ref(),
                                        remote_parent_id,
                                        canonical.completed,
                                    )
                                    .await?;
                                if updated.remote_id != current_remote_id {
                                    remote_to_canonical.remove(&(
                                        ep.provider_id.clone(),
                                        ep.list_id.clone(),
                                        current_remote_id,
                                    ));
                                    current_remote_id = updated.remote_id.clone();
                                    target_remote_ids.insert(
                                        (ep.index, canonical_id.clone()),
                                        current_remote_id.clone(),
                                    );
                                    remote_to_canonical.insert(
                                        (
                                            ep.provider_id.clone(),
                                            ep.list_id.clone(),
                                            current_remote_id.clone(),
                                        ),
                                        canonical_id.clone(),
                                    );
                                }
                                current_completed = updated.completed;
                                last_modified = updated.modified_at.or(last_modified);
                                last_remote_parent = updated.remote_parent_id;
                                last_resolved_parent = resolve_parent_id(
                                    ep,
                                    last_remote_parent.as_deref(),
                                    remote_to_canonical,
                                );
                                last_recurrence = updated.recurrence;
                                // Persist the field update immediately with current_completed so a
                                // blocked reopen or failing set_completed cannot leave a stale binding hash.
                                let post_update_hash = expected_projection_hash(
                                    canonical,
                                    last_recurrence.as_ref(),
                                    last_resolved_parent.as_deref(),
                                    ep,
                                    current_completed,
                                );
                                self.store.upsert_binding(&ProviderBinding {
                                    group_id: group.id.clone(),
                                    canonical_id: canonical_id.clone(),
                                    provider_id: ep.provider_id.clone(),
                                    list_id: ep.list_id.clone(),
                                    remote_task_id: current_remote_id.clone(),
                                    remote_parent_id: last_remote_parent.clone(),
                                    content_hash: Some(post_update_hash),
                                    remote_modified_at: last_modified,
                                    last_synced_at: Some(Utc::now()),
                                })?;
                            }
                            report.updated += 1;
                            self.emit(
                                report,
                                SyncEvent::TaskUpdated {
                                    group_id: group.id.clone(),
                                    canonical_id: canonical_id.clone(),
                                    provider_id: ep.provider_id.clone(),
                                },
                            );
                        }

                        let post_completion_differs = current_completed != canonical.completed;
                        let reopen_blocked = post_completion_differs
                            && current_completed
                            && !canonical.completed
                            && !ep.caps.reopen;
                        if reopen_blocked {
                            report.skipped += 1;
                            let message = format!(
                                "provider '{}' does not support reopening completed task '{}'",
                                ep.provider_id, canonical_id
                            );
                            report.warnings.push(message.clone());
                            self.emit(
                                report,
                                SyncEvent::Warning {
                                    group_id: group.id.clone(),
                                    message,
                                },
                            );
                        } else if post_completion_differs {
                            if !dry_run {
                                let completed_remote = ep
                                    .provider
                                    .set_completed(
                                        &ep.list_id,
                                        &current_remote_id,
                                        canonical.completed,
                                    )
                                    .await?;
                                last_modified = completed_remote.modified_at.or(last_modified);
                                let post_complete_hash = expected_projection_hash(
                                    canonical,
                                    last_recurrence.as_ref(),
                                    last_resolved_parent.as_deref(),
                                    ep,
                                    canonical.completed,
                                );
                                self.store.upsert_binding(&ProviderBinding {
                                    group_id: group.id.clone(),
                                    canonical_id: canonical_id.clone(),
                                    provider_id: ep.provider_id.clone(),
                                    list_id: ep.list_id.clone(),
                                    remote_task_id: current_remote_id,
                                    remote_parent_id: last_remote_parent,
                                    content_hash: Some(post_complete_hash),
                                    remote_modified_at: last_modified,
                                    last_synced_at: Some(Utc::now()),
                                })?;
                            }
                            if canonical.completed {
                                report.completed += 1;
                            } else {
                                report.reopened += 1;
                            }
                            self.emit(
                                report,
                                SyncEvent::TaskCompleted {
                                    group_id: group.id.clone(),
                                    canonical_id: canonical_id.clone(),
                                    provider_id: ep.provider_id.clone(),
                                    completed: canonical.completed,
                                },
                            );
                        }
                    }
                    WriteOp::CreateOrBindRollover => {
                        unreachable!("rollover ops are handled after primary ops")
                    }
                }
            }

            if !rollover_ids.is_empty() && !dry_run {
                rollover_ids.sort();
                let fetched = ep
                    .provider
                    .fetch_tasks(
                        &ep.list_id,
                        FetchScope::Incremental {
                            completed_since: Utc::now(),
                        },
                    )
                    .await?;
                let mut candidates: Vec<RemoteTask> = fetched
                    .into_iter()
                    .filter(|rt| {
                        !rt.deleted
                            && !rt.completed
                            && !remote_to_canonical.contains_key(&(
                                ep.provider_id.clone(),
                                ep.list_id.clone(),
                                rt.remote_id.clone(),
                            ))
                    })
                    .collect();
                candidates.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));
                let mut consumed_remote_ids = HashSet::new();

                for canonical_id in rollover_ids {
                    let canonical = canonical_map
                        .get(&canonical_id)
                        .expect("canonical task must exist");
                    let target_key = canonical_dedup_key(canonical);
                    let target_title = normalize_title(&canonical.title);
                    let target_time = schedule_time_of_day(&canonical.schedule);

                    let matched_idx = candidates
                        .iter()
                        .position(|rt| {
                            !consumed_remote_ids.contains(&rt.remote_id)
                                && DedupKey::from_remote(rt) == target_key
                        })
                        .or_else(|| {
                            let cand_rule = canonical.recurrence.as_ref()?;
                            candidates.iter().position(|rt| {
                                !consumed_remote_ids.contains(&rt.remote_id)
                                    && normalize_title(&rt.title) == target_title
                                    && schedule_time_of_day(&rt.schedule) == target_time
                                    && rt
                                        .recurrence
                                        .as_ref()
                                        .is_some_and(|r| cand_rule.same_series_pattern(r))
                            })
                        });

                    let Some(idx) = matched_idx else {
                        // Leave unbound so a subsequent poll binds the delayed rollover occurrence.
                        continue;
                    };

                    let spawned = &candidates[idx];
                    consumed_remote_ids.insert(spawned.remote_id.clone());
                    target_remote_ids
                        .insert((ep.index, canonical_id.clone()), spawned.remote_id.clone());
                    remote_to_canonical.insert(
                        (
                            ep.provider_id.clone(),
                            ep.list_id.clone(),
                            spawned.remote_id.clone(),
                        ),
                        canonical_id.clone(),
                    );
                    let resolved_parent = resolve_parent_id(
                        ep,
                        spawned.remote_parent_id.as_deref(),
                        remote_to_canonical,
                    );
                    let observed_hash =
                        observed_projection_hash(spawned, resolved_parent.as_deref(), ep);
                    let in_cycle_break = broken_cycle_edges.contains(&canonical_id);
                    let expected_parent = if ep.caps.subtasks_read && ep.caps.subtasks_write {
                        if in_cycle_break {
                            resolved_parent.as_deref()
                        } else {
                            canonical.parent_id.as_deref()
                        }
                    } else {
                        resolved_parent.as_deref()
                    };
                    let expected_hash = expected_projection_hash(
                        canonical,
                        spawned.recurrence.as_ref(),
                        expected_parent,
                        ep,
                        canonical.completed,
                    );
                    if observed_hash == expected_hash {
                        self.store.upsert_binding(&ProviderBinding {
                            group_id: group.id.clone(),
                            canonical_id: canonical_id.clone(),
                            provider_id: ep.provider_id.clone(),
                            list_id: ep.list_id.clone(),
                            remote_task_id: spawned.remote_id.clone(),
                            remote_parent_id: spawned.remote_parent_id.clone(),
                            content_hash: Some(expected_hash),
                            remote_modified_at: spawned.modified_at,
                            last_synced_at: Some(Utc::now()),
                        })?;
                    } else {
                        let remote_parent_id = if ep.caps.subtasks_write && !in_cycle_break {
                            canonical
                                .parent_id
                                .as_deref()
                                .filter(|pid| *pid != canonical.id.as_str())
                                .and_then(|pid| target_remote_ids.get(&(ep.index, pid.to_string())))
                                .map(String::as_str)
                        } else {
                            None
                        };
                        let updated = ep
                            .provider
                            .update_task_with_prev_recurrence(
                                &ep.list_id,
                                &spawned.remote_id,
                                canonical,
                                spawned.recurrence.as_ref(),
                                remote_parent_id,
                                canonical.completed,
                            )
                            .await?;
                        let mut current_remote_id = spawned.remote_id.clone();
                        if updated.remote_id != current_remote_id {
                            remote_to_canonical.remove(&(
                                ep.provider_id.clone(),
                                ep.list_id.clone(),
                                current_remote_id,
                            ));
                            current_remote_id = updated.remote_id.clone();
                            target_remote_ids.insert(
                                (ep.index, canonical_id.clone()),
                                current_remote_id.clone(),
                            );
                            remote_to_canonical.insert(
                                (
                                    ep.provider_id.clone(),
                                    ep.list_id.clone(),
                                    current_remote_id.clone(),
                                ),
                                canonical_id.clone(),
                            );
                        }
                        let updated_parent = resolve_parent_id(
                            ep,
                            updated.remote_parent_id.as_deref(),
                            remote_to_canonical,
                        );
                        let post_hash = expected_projection_hash(
                            canonical,
                            updated.recurrence.as_ref(),
                            updated_parent.as_deref(),
                            ep,
                            updated.completed,
                        );
                        self.store.upsert_binding(&ProviderBinding {
                            group_id: group.id.clone(),
                            canonical_id: canonical_id.clone(),
                            provider_id: ep.provider_id.clone(),
                            list_id: ep.list_id.clone(),
                            remote_task_id: current_remote_id,
                            remote_parent_id: updated.remote_parent_id,
                            content_hash: Some(post_hash),
                            remote_modified_at: updated.modified_at.or(spawned.modified_at),
                            last_synced_at: Some(Utc::now()),
                        })?;
                        report.updated += 1;
                        self.emit(
                            report,
                            SyncEvent::TaskUpdated {
                                group_id: group.id.clone(),
                                canonical_id: canonical_id.clone(),
                                provider_id: ep.provider_id.clone(),
                            },
                        );
                    }
                }
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_deletes(
        &self,
        group: &SyncGroupConfig,
        dry_run: bool,
        endpoints: &[EndpointCtx],
        canonical_map: &mut BTreeMap<String, CanonicalTask>,
        mut planned_deletes: Vec<PlannedDelete>,
        delete_cleanup: HashMap<String, (Vec<EndpointKey>, usize)>,
        elicitation_blocked_providers: &mut HashSet<String>,
        report: &mut GroupSyncReport,
    ) -> Result<()> {
        planned_deletes.sort_by(|a, b| {
            a.target_idx
                .cmp(&b.target_idx)
                .then_with(|| a.remote_task_id.cmp(&b.remote_task_id))
        });

        let mut succeeded_by_canonical: HashMap<String, usize> = HashMap::new();

        for pd in planned_deletes {
            let ep = &endpoints[pd.target_idx];
            if elicitation_blocked_providers.contains(&ep.provider_id) {
                report.elicitation_blocked = true;
                continue;
            }
            if dry_run {
                report.deleted += 1;
                self.emit(
                    report,
                    SyncEvent::TaskDeleted {
                        group_id: group.id.clone(),
                        canonical_id: pd.canonical_id,
                        provider_id: ep.provider_id.clone(),
                    },
                );
                continue;
            }

            match ep
                .provider
                .delete_task(&ep.list_id, &pd.remote_task_id)
                .await
            {
                Ok(()) => {
                    self.store
                        .delete_binding(&pd.canonical_id, &ep.provider_id, &ep.list_id)?;
                    *succeeded_by_canonical
                        .entry(pd.canonical_id.clone())
                        .or_default() += 1;
                    report.deleted += 1;
                    self.emit(
                        report,
                        SyncEvent::TaskDeleted {
                            group_id: group.id.clone(),
                            canonical_id: pd.canonical_id,
                            provider_id: ep.provider_id.clone(),
                        },
                    );
                }
                Err(TaskTwineError::ElicitationRequired(msg)) => {
                    elicitation_blocked_providers.insert(ep.provider_id.clone());
                    report.elicitation_blocked = true;
                    let message = format!(
                        "deletes disabled for provider '{}' after elicitation requirement: {msg}",
                        ep.provider_id
                    );
                    report.warnings.push(message.clone());
                    self.emit(
                        report,
                        SyncEvent::Warning {
                            group_id: group.id.clone(),
                            message,
                        },
                    );
                }
                Err(err) => return Err(err),
            }
        }

        if !dry_run {
            let now = Utc::now();
            for (canonical_id, (deleting_endpoints, required_count)) in delete_cleanup {
                let done_count = succeeded_by_canonical
                    .get(&canonical_id)
                    .copied()
                    .unwrap_or(0);
                if done_count == required_count {
                    for (pid, lid) in deleting_endpoints {
                        self.store.delete_binding(&canonical_id, &pid, &lid)?;
                    }
                    if let Some(task) = canonical_map.get_mut(&canonical_id) {
                        task.deleted_at = Some(now);
                        self.store.upsert_canonical_task(task)?;
                    }
                }
            }
        }

        Ok(())
    }
}

struct EndpointCtx {
    index: usize,
    provider_id: String,
    provider: Arc<dyn TaskProvider>,
    kind: ProviderKind,
    caps: ProviderCapabilities,
    list_id: String,
    list_exists: bool,
    observed: HashMap<String, RemoteOutcome>,
}

#[derive(Debug, Clone)]
enum RemoteOutcome {
    Present(Box<RemoteTask>),
    Deleted { modified_at: Option<DateTime<Utc>> },
}

struct PresentEndpoint {
    ep_idx: usize,
    remote: RemoteTask,
    resolved_parent: Option<String>,
    observed_hash: String,
    changed: bool,
    prev_binding_hash: Option<String>,
    prev_binding_modified_at: Option<DateTime<Utc>>,
    force_binding_upsert: bool,
}

struct PlannedWrite {
    canonical_id: String,
    endpoint_idx: usize,
    op: WriteOp,
}

enum WriteOp {
    Create,
    CreateOrBindRollover,
    Update {
        remote_task_id: String,
        prev_remote: Box<RemoteTask>,
        prev_resolved_parent: Option<String>,
    },
}

struct PlannedDelete {
    canonical_id: String,
    target_idx: usize,
    remote_task_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DedupKey {
    normalized_title: String,
    scheduled_date: Option<NaiveDate>,
    scheduled_time: Option<NaiveTime>,
    completed: bool,
}

impl DedupKey {
    fn from_remote(task: &RemoteTask) -> Self {
        let (scheduled_date, scheduled_time) = match task.schedule {
            TaskSchedule::Unscheduled => (None, None),
            TaskSchedule::AllDay { date } => (Some(date), None),
            TaskSchedule::Timed { date, time, .. } => {
                let truncated = NaiveTime::from_hms_opt(time.hour(), time.minute(), time.second())
                    .unwrap_or(time);
                (Some(date), Some(truncated))
            }
        };
        Self {
            normalized_title: normalize_title(&task.title),
            scheduled_date,
            scheduled_time,
            completed: task.completed,
        }
    }
}

#[derive(Serialize)]
struct Projection<'a> {
    title: &'a str,
    notes: Option<&'a str>,
    completed: bool,
    schedule: ProjectedSchedule<'a>,
    deadline_date: Option<String>,
    recurrence: Option<&'a RecurrenceRule>,
    starred: Option<bool>,
    priority: Option<u8>,
    parent_id: Option<&'a str>,
}

#[derive(Serialize)]
enum ProjectedSchedule<'a> {
    Unscheduled,
    Date {
        date: String,
    },
    AllDay {
        date: String,
    },
    Timed {
        date: String,
        time: String,
        timezone: &'a str,
    },
}

async fn lookup_remote_task(
    provider: &dyn TaskProvider,
    list_id: &str,
    remote_id: &str,
) -> Result<RemoteOutcome> {
    match provider.get_task(list_id, remote_id).await {
        Ok(Some(task)) if task.deleted => Ok(RemoteOutcome::Deleted {
            modified_at: task.modified_at,
        }),
        Ok(Some(task)) => Ok(RemoteOutcome::Present(Box::new(task))),
        Ok(None) | Err(TaskTwineError::NotFound(_)) => {
            Ok(RemoteOutcome::Deleted { modified_at: None })
        }
        Err(err) => Err(err),
    }
}

async fn resolve_container(
    provider: &dyn TaskProvider,
    endpoint: &GroupEndpoint,
    dry_run: bool,
) -> Result<Option<RemoteList>> {
    if !dry_run {
        return provider.ensure_container(&endpoint.list).await.map(Some);
    }
    let containers = provider.list_containers().await?;
    Ok(containers.into_iter().find(|list| {
        list.id == endpoint.list
            || list.title == endpoint.list
            || (endpoint.list == DEFAULT_GOOGLE_LIST && list.is_default)
    }))
}

fn discover_unlinked_groups(
    group: &SyncGroupConfig,
    endpoints: &[EndpointCtx],
    remote_to_canonical: &mut HashMap<(String, String, String), String>,
) -> Vec<(String, Vec<(usize, RemoteTask)>)> {
    let mut buckets: BTreeMap<DedupKey, BTreeMap<usize, VecDeque<RemoteTask>>> = BTreeMap::new();

    for ep in endpoints {
        let mut unlinked: Vec<&RemoteTask> = ep
            .observed
            .values()
            .filter_map(|outcome| match outcome {
                RemoteOutcome::Present(rt) => Some(rt.as_ref()),
                RemoteOutcome::Deleted { .. } => None,
            })
            .filter(|rt| {
                !remote_to_canonical.contains_key(&(
                    ep.provider_id.clone(),
                    ep.list_id.clone(),
                    rt.remote_id.clone(),
                ))
            })
            .filter(|rt| matches_group_filters(rt, group))
            .collect();
        unlinked.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));

        for rt in unlinked {
            buckets
                .entry(DedupKey::from_remote(rt))
                .or_default()
                .entry(ep.index)
                .or_default()
                .push_back(rt.clone());
        }
    }

    let mut result = Vec::new();
    for by_ep in buckets.into_values() {
        let mut queues = by_ep;
        loop {
            let mut matched = Vec::new();
            for (ep_idx, queue) in &mut queues {
                if let Some(rt) = queue.pop_front() {
                    matched.push((*ep_idx, rt));
                }
            }
            if matched.is_empty() {
                break;
            }
            let canonical_id = Uuid::new_v4().to_string();
            for (ep_idx, rt) in &matched {
                let ep = &endpoints[*ep_idx];
                remote_to_canonical.insert(
                    (
                        ep.provider_id.clone(),
                        ep.list_id.clone(),
                        rt.remote_id.clone(),
                    ),
                    canonical_id.clone(),
                );
            }
            result.push((canonical_id, matched));
        }
    }
    result
}

fn matches_group_filters(task: &RemoteTask, group: &SyncGroupConfig) -> bool {
    if group.only_scheduled && matches!(task.schedule, TaskSchedule::Unscheduled) {
        return false;
    }
    if !group.include_completed && task.completed {
        return false;
    }
    true
}

fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn supports_deadline(kind: ProviderKind) -> bool {
    matches!(kind, ProviderKind::Google)
}

fn resolve_parent_id(
    ep: &EndpointCtx,
    remote_parent_id: Option<&str>,
    remote_to_canonical: &HashMap<(String, String, String), String>,
) -> Option<String> {
    if !ep.caps.subtasks_read {
        return None;
    }
    let parent_remote = remote_parent_id?;
    remote_to_canonical
        .get(&(
            ep.provider_id.clone(),
            ep.list_id.clone(),
            parent_remote.to_string(),
        ))
        .cloned()
}

fn observed_projection_hash(
    remote: &RemoteTask,
    resolved_parent_id: Option<&str>,
    ep: &EndpointCtx,
) -> String {
    observed_projection_hash_inner(
        remote,
        resolved_parent_id,
        ep,
        remote.completed,
        !remote.completed,
    )
}

fn observed_projection_hash_inner(
    remote: &RemoteTask,
    resolved_parent_id: Option<&str>,
    ep: &EndpointCtx,
    completed: bool,
    include_recurrence: bool,
) -> String {
    projection_hash_inner(
        &remote.title,
        remote.notes.as_deref(),
        completed,
        &remote.schedule,
        remote.deadline_date,
        remote.recurrence.as_ref(),
        remote.starred,
        remote.priority,
        resolved_parent_id,
        ep.caps,
        ep.kind,
        include_recurrence,
    )
}

fn expected_projection_hash(
    canonical: &CanonicalTask,
    prev_remote_recurrence: Option<&RecurrenceRule>,
    prev_remote_parent: Option<&str>,
    ep: &EndpointCtx,
    completed: bool,
) -> String {
    expected_projection_hash_inner(
        canonical,
        prev_remote_recurrence,
        prev_remote_parent,
        ep,
        completed,
        !completed,
    )
}

fn expected_projection_hash_inner(
    canonical: &CanonicalTask,
    prev_remote_recurrence: Option<&RecurrenceRule>,
    prev_remote_parent: Option<&str>,
    ep: &EndpointCtx,
    completed: bool,
    include_recurrence: bool,
) -> String {
    let recurrence = if ep.caps.recurrence_read && ep.caps.recurrence_write {
        canonical.recurrence.as_ref()
    } else {
        prev_remote_recurrence
    };
    let parent_id = if ep.caps.subtasks_read {
        prev_remote_parent
    } else {
        None
    };
    projection_hash_inner(
        &canonical.title,
        canonical.notes.as_deref(),
        completed,
        &canonical.schedule,
        canonical.deadline_date,
        recurrence,
        canonical.starred,
        canonical.priority,
        parent_id,
        ep.caps,
        ep.kind,
        include_recurrence,
    )
}

#[allow(clippy::too_many_arguments)]
fn projection_hash_inner(
    title: &str,
    notes: Option<&str>,
    completed: bool,
    schedule: &TaskSchedule,
    deadline_date: Option<NaiveDate>,
    recurrence: Option<&RecurrenceRule>,
    starred: bool,
    priority: Option<u8>,
    canonical_parent_id: Option<&str>,
    caps: ProviderCapabilities,
    kind: ProviderKind,
    include_recurrence: bool,
) -> String {
    let projected_schedule = if caps.due_time {
        match schedule {
            TaskSchedule::Unscheduled => ProjectedSchedule::Unscheduled,
            TaskSchedule::AllDay { date } => ProjectedSchedule::AllDay {
                date: date.format("%Y-%m-%d").to_string(),
            },
            TaskSchedule::Timed {
                date,
                time,
                timezone,
            } => ProjectedSchedule::Timed {
                date: date.format("%Y-%m-%d").to_string(),
                time: time.format("%H:%M:%S").to_string(),
                timezone: timezone.as_str(),
            },
        }
    } else {
        match schedule {
            TaskSchedule::Unscheduled => ProjectedSchedule::Unscheduled,
            TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. } => {
                ProjectedSchedule::Date {
                    date: date.format("%Y-%m-%d").to_string(),
                }
            }
        }
    };

    let normalized_recurrence = if include_recurrence
        && caps.recurrence_read
        && !matches!(schedule, TaskSchedule::Unscheduled)
    {
        recurrence.map(RecurrenceRule::normalized)
    } else {
        None
    };

    let projection = Projection {
        title,
        notes: notes.filter(|s| !s.is_empty()),
        completed,
        schedule: projected_schedule,
        deadline_date: supports_deadline(kind)
            .then_some(deadline_date)
            .flatten()
            .map(|d| d.format("%Y-%m-%d").to_string()),
        recurrence: normalized_recurrence.as_ref(),
        starred: caps.starred.then_some(starred),
        priority: caps.priority.then_some(priority).flatten(),
        parent_id: caps.subtasks_read.then_some(canonical_parent_id).flatten(),
    };

    let bytes = serde_json::to_vec(&projection).expect("projection serialization cannot fail");
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn blank_canonical(id: &str, group_id: &str) -> CanonicalTask {
    CanonicalTask {
        id: id.to_string(),
        group_id: group_id.to_string(),
        title: String::new(),
        notes: None,
        completed: false,
        completed_at: None,
        schedule: TaskSchedule::Unscheduled,
        deadline_date: None,
        recurrence: None,
        starred: false,
        priority: None,
        parent_id: None,
        position: None,
        modified_at: None,
        deleted_at: None,
    }
}

/// Higher-priority entries sort last so their fields take precedence during sequential merge.
fn merge_priority_key(ep: &EndpointCtx) -> (u8, std::cmp::Reverse<usize>) {
    let kind_rank = match ep.kind {
        ProviderKind::Google => 1,
        ProviderKind::Apple => 0,
    };
    (kind_rank, std::cmp::Reverse(ep.index))
}

fn merge_dedup_into_canonical(
    canonical: &mut CanonicalTask,
    remote: &RemoteTask,
    resolved_parent_id: Option<String>,
    caps: ProviderCapabilities,
    kind: ProviderKind,
) {
    let existing_notes = canonical.notes.clone();
    let existing_modified = canonical.modified_at;
    merge_remote_into_canonical(canonical, remote, resolved_parent_id, caps, kind);
    if canonical.notes.is_none() {
        canonical.notes = existing_notes;
    }
    canonical.modified_at = match (existing_modified, remote.modified_at) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
}

fn merge_remote_into_canonical(
    canonical: &mut CanonicalTask,
    remote: &RemoteTask,
    resolved_parent_id: Option<String>,
    caps: ProviderCapabilities,
    kind: ProviderKind,
) {
    canonical.title = remote.title.clone();
    canonical.notes = remote.notes.clone().filter(|s| !s.is_empty());
    canonical.completed = remote.completed;
    canonical.completed_at = if remote.completed {
        remote.completed_at.or(canonical.completed_at)
    } else {
        None
    };
    canonical.schedule = if caps.due_time {
        remote.schedule.clone()
    } else {
        match (&canonical.schedule, &remote.schedule) {
            (
                TaskSchedule::Timed {
                    date: existing_date,
                    time,
                    timezone,
                },
                TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. },
            ) if existing_date == date => TaskSchedule::Timed {
                date: *date,
                time: *time,
                timezone: timezone.clone(),
            },
            (_, TaskSchedule::Unscheduled) => TaskSchedule::Unscheduled,
            (_, TaskSchedule::AllDay { date } | TaskSchedule::Timed { date, .. }) => {
                TaskSchedule::AllDay { date: *date }
            }
        }
    };
    if supports_deadline(kind) {
        canonical.deadline_date = remote.deadline_date;
    }
    if caps.recurrence_read
        && (!remote.completed || (canonical.recurrence.is_none() && remote.recurrence.is_some()))
    {
        canonical.recurrence = remote.recurrence.clone();
    }
    if caps.starred {
        canonical.starred = remote.starred;
    }
    if caps.priority {
        canonical.priority = remote.priority;
    }
    if caps.subtasks_read {
        canonical.parent_id = resolved_parent_id;
    }
    if remote.position.is_some() {
        canonical.position = remote.position.clone();
    }
    canonical.modified_at = remote.modified_at.or(canonical.modified_at);
}

fn conflict_rank(
    policy: ConflictPolicy,
    ep: &EndpointCtx,
    modified_at: Option<DateTime<Utc>>,
) -> (u8, Option<DateTime<Utc>>, u8, std::cmp::Reverse<usize>) {
    let policy_pref = match policy {
        ConflictPolicy::NewestWins => 0,
        ConflictPolicy::GoogleWins => u8::from(matches!(ep.kind, ProviderKind::Google)),
        ConflictPolicy::AppleWins => u8::from(matches!(ep.kind, ProviderKind::Apple)),
    };
    let tie_kind = u8::from(matches!(ep.kind, ProviderKind::Google));
    (
        policy_pref,
        modified_at,
        tie_kind,
        std::cmp::Reverse(ep.index),
    )
}

fn pick_edit_winner<'a>(
    policy: ConflictPolicy,
    endpoints: &[EndpointCtx],
    changed_present: &[&'a PresentEndpoint],
) -> &'a PresentEndpoint {
    changed_present
        .iter()
        .max_by_key(|pe| conflict_rank(policy, &endpoints[pe.ep_idx], pe.remote.modified_at))
        .expect("changed_present must be non-empty")
}

fn apply_changed_merges(
    canonical: &mut CanonicalTask,
    endpoints: &[EndpointCtx],
    changed_present: &[&PresentEndpoint],
    policy: ConflictPolicy,
) {
    let mut ordered: Vec<&PresentEndpoint> = changed_present.to_vec();
    ordered.sort_by_key(|pe| conflict_rank(policy, &endpoints[pe.ep_idx], pe.remote.modified_at));
    for pe in ordered {
        let ep = &endpoints[pe.ep_idx];
        merge_remote_into_canonical(
            canonical,
            &pe.remote,
            pe.resolved_parent.clone(),
            ep.caps,
            ep.kind,
        );
    }
}

fn resolve_delete_vs_edit(
    policy: ConflictPolicy,
    delete_policy: DeletePolicy,
    endpoints: &[EndpointCtx],
    present: &[PresentEndpoint],
    changed_present: &[&PresentEndpoint],
    deleted: &[DeletedEndpoint],
) -> (bool, String, bool) {
    let best_edit = pick_edit_winner(policy, endpoints, changed_present);
    let best_delete = deleted
        .iter()
        .max_by_key(|(idx, _, modified_at)| conflict_rank(policy, &endpoints[*idx], *modified_at))
        .expect("deleted must be non-empty");

    let edit_ep = &endpoints[best_edit.ep_idx];
    let del_ep = &endpoints[best_delete.0];

    let mut edit_wins = match policy {
        ConflictPolicy::NewestWins => {
            // Preserve modified data unless the deletion carries a strictly newer timestamp.
            match (best_delete.2, best_edit.remote.modified_at) {
                (Some(del_ts), Some(edit_ts)) => edit_ts >= del_ts,
                (Some(_), None) => false,
                (None, _) => true,
            }
        }
        ConflictPolicy::GoogleWins => {
            if matches!(edit_ep.kind, ProviderKind::Google) {
                true
            } else {
                !matches!(del_ep.kind, ProviderKind::Google)
            }
        }
        ConflictPolicy::AppleWins => {
            if matches!(edit_ep.kind, ProviderKind::Apple) {
                true
            } else {
                !matches!(del_ep.kind, ProviderKind::Apple)
            }
        }
    };

    let can_delete_surviving = present.iter().all(|pe| {
        let target_ep = &endpoints[pe.ep_idx];
        target_ep.caps.delete
            && deleted.iter().any(|(src_idx, _, _)| {
                delete_allowed(delete_policy, endpoints[*src_idx].kind, target_ep.kind)
            })
    });
    let mut delete_overridden = false;
    if !edit_wins && !can_delete_surviving {
        edit_wins = true;
        delete_overridden = true;
    }

    let winner_provider_id = if edit_wins {
        edit_ep.provider_id.clone()
    } else {
        del_ep.provider_id.clone()
    };
    (edit_wins, winner_provider_id, delete_overridden)
}

fn delete_allowed(policy: DeletePolicy, source: ProviderKind, target: ProviderKind) -> bool {
    match policy {
        DeletePolicy::TwoWay => true,
        DeletePolicy::NoDelete => false,
        DeletePolicy::GoogleToApple => {
            matches!(
                (source, target),
                (ProviderKind::Google, ProviderKind::Apple)
            )
        }
        DeletePolicy::AppleToGoogle => {
            matches!(
                (source, target),
                (ProviderKind::Apple, ProviderKind::Google)
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn queue_present_and_unbound_writes(
    group_id: &str,
    canonical: &CanonicalTask,
    endpoints: &[EndpointCtx],
    present: &[PresentEndpoint],
    unbound: &[usize],
    broken_cycle_edges: &HashSet<String>,
    bindings_to_upsert: &mut Vec<ProviderBinding>,
    planned_writes: &mut Vec<PlannedWrite>,
) {
    let in_cycle_break = broken_cycle_edges.contains(&canonical.id);
    for pe in present {
        let ep = &endpoints[pe.ep_idx];
        let expected_parent = if ep.caps.subtasks_read && ep.caps.subtasks_write {
            if in_cycle_break {
                pe.resolved_parent.as_deref()
            } else {
                canonical.parent_id.as_deref()
            }
        } else {
            pe.resolved_parent.as_deref()
        };
        let expected_hash = expected_projection_hash(
            canonical,
            pe.remote.recurrence.as_ref(),
            expected_parent,
            ep,
            canonical.completed,
        );
        if pe.observed_hash == expected_hash {
            if pe.force_binding_upsert
                || pe.prev_binding_hash.as_deref() != Some(expected_hash.as_str())
                || pe.prev_binding_modified_at != pe.remote.modified_at
            {
                bindings_to_upsert.push(ProviderBinding {
                    group_id: group_id.to_string(),
                    canonical_id: canonical.id.clone(),
                    provider_id: ep.provider_id.clone(),
                    list_id: ep.list_id.clone(),
                    remote_task_id: pe.remote.remote_id.clone(),
                    remote_parent_id: pe.remote.remote_parent_id.clone(),
                    content_hash: Some(expected_hash),
                    remote_modified_at: pe.remote.modified_at,
                    last_synced_at: Some(Utc::now()),
                });
            }
        } else {
            planned_writes.push(PlannedWrite {
                canonical_id: canonical.id.clone(),
                endpoint_idx: ep.index,
                op: WriteOp::Update {
                    remote_task_id: pe.remote.remote_id.clone(),
                    prev_remote: Box::new(pe.remote.clone()),
                    prev_resolved_parent: pe.resolved_parent.clone(),
                },
            });
        }
    }

    for ep_idx in unbound {
        planned_writes.push(PlannedWrite {
            canonical_id: canonical.id.clone(),
            endpoint_idx: *ep_idx,
            op: WriteOp::Create,
        });
    }
}

/// Returns canonical IDs whose `parent_id` edge must be omitted to keep active tasks acyclic.
fn find_cycle_breaking_nodes(
    canonical_map: &BTreeMap<String, CanonicalTask>,
    excluded_ids: &HashSet<String>,
) -> HashSet<String> {
    let mut accepted_parent: HashMap<&str, &str> = HashMap::new();
    let mut broken = HashSet::new();

    for (id, task) in canonical_map {
        if task.deleted_at.is_some() || excluded_ids.contains(id) {
            continue;
        }
        let Some(parent_id) = task.parent_id.as_deref() else {
            continue;
        };
        if parent_id == id.as_str() {
            broken.insert(id.clone());
            continue;
        }
        let mut cur = Some(parent_id);
        let mut creates_cycle = false;
        while let Some(node) = cur {
            if node == id.as_str() {
                creates_cycle = true;
                break;
            }
            cur = accepted_parent.get(node).copied();
        }
        if creates_cycle {
            broken.insert(id.clone());
        } else {
            accepted_parent.insert(id.as_str(), parent_id);
        }
    }

    broken
}

fn canonical_dedup_key(task: &CanonicalTask) -> DedupKey {
    let (scheduled_date, scheduled_time) = match task.schedule {
        TaskSchedule::Unscheduled => (None, None),
        TaskSchedule::AllDay { date } => (Some(date), None),
        TaskSchedule::Timed { date, time, .. } => {
            let truncated =
                NaiveTime::from_hms_opt(time.hour(), time.minute(), time.second()).unwrap_or(time);
            (Some(date), Some(truncated))
        }
    };
    DedupKey {
        normalized_title: normalize_title(&task.title),
        scheduled_date,
        scheduled_time,
        completed: task.completed,
    }
}

fn rebind_detached_unlinked(
    group: &SyncGroupConfig,
    endpoints: &[EndpointCtx],
    canonical_map: &BTreeMap<String, CanonicalTask>,
    stale_tombstoned_ids: &HashSet<String>,
    detached_by_ep: &BTreeMap<usize, Vec<(String, Option<String>)>>,
    bindings_by_canonical: &mut BindingsByCanonical,
    remote_to_canonical: &mut HashMap<(String, String, String), String>,
) {
    for (ep_idx, detached_entries) in detached_by_ep {
        let ep = &endpoints[*ep_idx];
        let mut candidates_by_key: BTreeMap<DedupKey, VecDeque<(String, Option<String>)>> =
            BTreeMap::new();
        for (canonical_id, prev_hash) in detached_entries {
            if stale_tombstoned_ids.contains(canonical_id) {
                continue;
            }
            if let Some(task) = canonical_map.get(canonical_id)
                && task.deleted_at.is_none()
            {
                candidates_by_key
                    .entry(canonical_dedup_key(task))
                    .or_default()
                    .push_back((canonical_id.clone(), prev_hash.clone()));
            }
        }

        let mut unlinked: Vec<&RemoteTask> = ep
            .observed
            .values()
            .filter_map(|outcome| match outcome {
                RemoteOutcome::Present(rt) => Some(rt.as_ref()),
                RemoteOutcome::Deleted { .. } => None,
            })
            .filter(|rt| {
                !remote_to_canonical.contains_key(&(
                    ep.provider_id.clone(),
                    ep.list_id.clone(),
                    rt.remote_id.clone(),
                ))
            })
            .collect();
        unlinked.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));

        for rt in unlinked {
            let key = DedupKey::from_remote(rt);
            if let Some(queue) = candidates_by_key.get_mut(&key)
                && let Some((canonical_id, prev_hash)) = queue.pop_front()
            {
                remote_to_canonical.insert(
                    (
                        ep.provider_id.clone(),
                        ep.list_id.clone(),
                        rt.remote_id.clone(),
                    ),
                    canonical_id.clone(),
                );
                bindings_by_canonical
                    .entry(canonical_id.clone())
                    .or_default()
                    .insert(
                        (ep.provider_id.clone(), ep.list_id.clone()),
                        ProviderBinding {
                            group_id: group.id.clone(),
                            canonical_id,
                            provider_id: ep.provider_id.clone(),
                            list_id: ep.list_id.clone(),
                            remote_task_id: rt.remote_id.clone(),
                            remote_parent_id: rt.remote_parent_id.clone(),
                            content_hash: prev_hash,
                            remote_modified_at: rt.modified_at,
                            last_synced_at: None,
                        },
                    );
            }
        }
    }
}

fn rebind_unbound_existing_canonical(
    group: &SyncGroupConfig,
    endpoints: &[EndpointCtx],
    canonical_map: &BTreeMap<String, CanonicalTask>,
    stale_tombstoned_ids: &HashSet<String>,
    bindings_by_canonical: &mut BindingsByCanonical,
    remote_to_canonical: &mut HashMap<(String, String, String), String>,
) {
    let mut newly_rebound: Vec<(usize, String, RemoteTask)> = Vec::new();
    for ep in endpoints {
        if !ep.list_exists {
            continue;
        }
        let ep_key = (ep.provider_id.clone(), ep.list_id.clone());
        let mut candidates_by_key: BTreeMap<DedupKey, VecDeque<String>> = BTreeMap::new();
        for (canonical_id, task) in canonical_map {
            if task.deleted_at.is_some() || stale_tombstoned_ids.contains(canonical_id) {
                continue;
            }
            let already_bound = bindings_by_canonical
                .get(canonical_id)
                .is_some_and(|m| m.contains_key(&ep_key));
            if !already_bound {
                candidates_by_key
                    .entry(canonical_dedup_key(task))
                    .or_default()
                    .push_back(canonical_id.clone());
            }
        }
        if candidates_by_key.is_empty() {
            continue;
        }

        let mut unlinked: Vec<&RemoteTask> = ep
            .observed
            .values()
            .filter_map(|outcome| match outcome {
                RemoteOutcome::Present(rt) => Some(rt.as_ref()),
                RemoteOutcome::Deleted { .. } => None,
            })
            .filter(|rt| {
                !remote_to_canonical.contains_key(&(
                    ep.provider_id.clone(),
                    ep.list_id.clone(),
                    rt.remote_id.clone(),
                ))
            })
            .collect();
        unlinked.sort_by(|a, b| a.remote_id.cmp(&b.remote_id));

        for rt in unlinked {
            let key = DedupKey::from_remote(rt);
            if let Some(queue) = candidates_by_key.get_mut(&key)
                && let Some(canonical_id) = queue.pop_front()
            {
                remote_to_canonical.insert(
                    (
                        ep.provider_id.clone(),
                        ep.list_id.clone(),
                        rt.remote_id.clone(),
                    ),
                    canonical_id.clone(),
                );
                newly_rebound.push((ep.index, canonical_id, rt.clone()));
            }
        }
    }

    for (ep_idx, canonical_id, rt) in newly_rebound {
        let ep = &endpoints[ep_idx];
        let resolved_parent =
            resolve_parent_id(ep, rt.remote_parent_id.as_deref(), remote_to_canonical);
        let observed_hash = observed_projection_hash(&rt, resolved_parent.as_deref(), ep);
        bindings_by_canonical
            .entry(canonical_id.clone())
            .or_default()
            .insert(
                (ep.provider_id.clone(), ep.list_id.clone()),
                ProviderBinding {
                    group_id: group.id.clone(),
                    canonical_id,
                    provider_id: ep.provider_id.clone(),
                    list_id: ep.list_id.clone(),
                    remote_task_id: rt.remote_id,
                    remote_parent_id: rt.remote_parent_id,
                    content_hash: Some(observed_hash),
                    remote_modified_at: rt.modified_at,
                    last_synced_at: None,
                },
            );
    }
}

/// Orders task IDs so parents precede children, appending cyclic nodes in sorted order.
fn topological_sort(
    ids: &[String],
    canonical_map: &BTreeMap<String, CanonicalTask>,
    broken_cycle_edges: &HashSet<String>,
) -> Vec<String> {
    let batch: BTreeSet<String> = ids.iter().cloned().collect();
    let mut in_degree: HashMap<String, usize> = batch.iter().map(|id| (id.clone(), 0)).collect();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();

    for id in &batch {
        if broken_cycle_edges.contains(id) {
            continue;
        }
        if let Some(parent_id) = canonical_map.get(id).and_then(|t| t.parent_id.as_deref())
            && parent_id != id.as_str()
            && batch.contains(parent_id)
        {
            *in_degree.entry(id.clone()).or_default() += 1;
            children
                .entry(parent_id.to_string())
                .or_default()
                .push(id.clone());
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter(|&(_, deg)| *deg == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut ordered = Vec::with_capacity(batch.len());

    while let Some(id) = ready.pop_first() {
        ordered.push(id.clone());
        if let Some(kids) = children.get(&id) {
            for kid in kids {
                if let Some(deg) = in_degree.get_mut(kid) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(kid.clone());
                    }
                }
            }
        }
    }

    if ordered.len() < batch.len() {
        let emitted: HashSet<String> = ordered.iter().cloned().collect();
        for id in &batch {
            if !emitted.contains(id) {
                ordered.push(id.clone());
            }
        }
    }

    ordered
}

fn schedule_date_and_time(schedule: &TaskSchedule) -> Option<(NaiveDate, Option<NaiveTime>)> {
    match schedule {
        TaskSchedule::Unscheduled => None,
        TaskSchedule::AllDay { date } => Some((*date, None)),
        TaskSchedule::Timed { date, time, .. } => {
            let truncated =
                NaiveTime::from_hms_opt(time.hour(), time.minute(), time.second()).unwrap_or(*time);
            Some((*date, Some(truncated)))
        }
    }
}

fn schedule_time_of_day(schedule: &TaskSchedule) -> Option<NaiveTime> {
    schedule_date_and_time(schedule).and_then(|(_, time)| time)
}

fn is_rollover_successor(prev: &CanonicalTask, candidate: &CanonicalTask) -> bool {
    if prev.deleted_at.is_some()
        || !prev.completed
        || candidate.deleted_at.is_some()
        || candidate.completed
    {
        return false;
    }
    let (Some(prev_rule), Some(cand_rule)) =
        (prev.recurrence.as_ref(), candidate.recurrence.as_ref())
    else {
        return false;
    };
    if !prev_rule.same_series_pattern(cand_rule) {
        return false;
    }
    if normalize_title(&prev.title) != normalize_title(&candidate.title) {
        return false;
    }
    let (Some((prev_date, prev_time)), Some((cand_date, cand_time))) = (
        schedule_date_and_time(&prev.schedule),
        schedule_date_and_time(&candidate.schedule),
    ) else {
        return false;
    };
    if prev_time != cand_time || cand_date <= prev_date {
        return false;
    }
    if prev_rule
        .next_occurrence_dates(prev_date)
        .contains(&cand_date)
    {
        return true;
    }
    if let Some(completed_at) = prev.completed_at {
        let done_date = completed_at.date_naive();
        if done_date > prev_date
            && let Some(threshold) = done_date.pred_opt()
        {
            let mut cur = prev_date;
            for _ in 0..400 {
                let Some(next) = prev_rule.next_occurrence_date(cur) else {
                    break;
                };
                if next >= threshold {
                    if next == cand_date {
                        return true;
                    }
                    if let Some(after) = prev_rule.next_occurrence_date(next)
                        && after == cand_date
                    {
                        return true;
                    }
                    break;
                }
                cur = next;
            }
        }
    }
    false
}

fn resolve_recurring_rollover_writes(
    endpoints: &[EndpointCtx],
    canonical_map: &BTreeMap<String, CanonicalTask>,
    bindings_by_canonical: &BindingsByCanonical,
    local_tombstones: &[(String, Vec<EndpointKey>)],
    planned_deletes: &[PlannedDelete],
    planned_writes: Vec<PlannedWrite>,
) -> Vec<PlannedWrite> {
    let tombstoned_ids: HashSet<&str> =
        local_tombstones.iter().map(|(id, _)| id.as_str()).collect();
    let deleting_on_ep: HashSet<(usize, &str)> = planned_deletes
        .iter()
        .map(|pd| (pd.target_idx, pd.canonical_id.as_str()))
        .collect();
    let completing_updates: HashSet<(usize, String)> = planned_writes
        .iter()
        .filter_map(|w| match &w.op {
            WriteOp::Update { prev_remote, .. }
                if !prev_remote.completed
                    && canonical_map
                        .get(&w.canonical_id)
                        .is_some_and(|c| c.completed) =>
            {
                Some((w.endpoint_idx, w.canonical_id.clone()))
            }
            _ => None,
        })
        .collect();

    let mut used_predecessors: HashSet<(usize, String)> = HashSet::new();
    let mut resolved = Vec::with_capacity(planned_writes.len());

    for write in planned_writes {
        let ep = &endpoints[write.endpoint_idx];
        if !matches!(write.op, WriteOp::Create) || !ep.caps.recurrence_write {
            resolved.push(write);
            continue;
        }
        let Some(candidate) = canonical_map.get(&write.canonical_id) else {
            resolved.push(write);
            continue;
        };
        if candidate.deleted_at.is_some() || candidate.completed || candidate.recurrence.is_none() {
            resolved.push(write);
            continue;
        }

        let ep_key = (ep.provider_id.clone(), ep.list_id.clone());
        let matched_prev = canonical_map.values().find(|prev| {
            if prev.id == candidate.id
                || prev.deleted_at.is_some()
                || !prev.completed
                || tombstoned_ids.contains(prev.id.as_str())
                || deleting_on_ep.contains(&(write.endpoint_idx, prev.id.as_str()))
                || used_predecessors.contains(&(write.endpoint_idx, prev.id.clone()))
            {
                return false;
            }
            let Some(binding) = bindings_by_canonical
                .get(&prev.id)
                .and_then(|m| m.get(&ep_key))
            else {
                return false;
            };
            match ep.observed.get(&binding.remote_task_id) {
                Some(RemoteOutcome::Deleted { .. }) => return false,
                Some(RemoteOutcome::Present(ep_rt))
                    if !ep_rt.completed && ep_rt.recurrence.is_none() =>
                {
                    return false;
                }
                _ => {}
            }
            is_rollover_successor(prev, candidate)
        });

        if let Some(prev) = matched_prev {
            used_predecessors.insert((write.endpoint_idx, prev.id.clone()));
            if completing_updates.contains(&(write.endpoint_idx, prev.id.clone())) {
                resolved.push(PlannedWrite {
                    canonical_id: write.canonical_id,
                    endpoint_idx: write.endpoint_idx,
                    op: WriteOp::CreateOrBindRollover,
                });
            }
            // Otherwise, the predecessor completed earlier on this endpoint; leave unbound so
            // a future poll binds the delayed rollover occurrence instead of duplicating it.
        } else {
            resolved.push(write);
        }
    }

    resolved
}
