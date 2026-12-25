//! Shared account, endpoint, list-reference, and credential-hygiene helpers for CLI workflows.

use std::path::{Path, PathBuf};

use taskmesh_core::auth::{OAuthClientCredentials, TokenStore};
use taskmesh_core::config::{
    AppConfig, DEFAULT_GOOGLE_ACCOUNT, DEFAULT_GOOGLE_LIST, DeletePolicy, GroupEndpoint,
    SyncGroupConfig, validate_account_name,
};
use taskmesh_core::error::{Result, TaskMeshError};
use taskmesh_core::model::RemoteList;
use taskmesh_core::provider::ProviderKind;
use taskmesh_provider_google::load_client_secret_file;

/// Outcome of removing a Google account profile and cleaning up its stored credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountRemovalOutcome {
    pub removed_token: bool,
    pub removed_client_credentials: bool,
    pub preserved_shared_default: bool,
}

/// Normalizes a user-supplied or drag-and-dropped filesystem path string.
///
/// Trims surrounding whitespace, strips one pair of matching outer quotes, unescapes
/// POSIX shell backslash escapes, and expands a leading `~` or `~/` using `home_dir`.
pub fn sanitize_input_path(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }

    let unquoted = strip_matching_quotes(trimmed);
    let unescaped = unescape_shell_chars(unquoted);

    if let Some(home) = home_dir {
        if unescaped == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = unescaped.strip_prefix("~/") {
            return home.join(rest);
        }
    }

    PathBuf::from(unescaped)
}

fn strip_matching_quotes(input: &str) -> &str {
    if input.len() >= 2
        && ((input.starts_with('\'') && input.ends_with('\''))
            || (input.starts_with('"') && input.ends_with('"')))
    {
        &input[1..input.len() - 1]
    } else {
        input
    }
}

fn unescape_shell_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && matches!(
                next,
                ' ' | '\\'
                    | '\''
                    | '"'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '&'
                    | ';'
                    | '!'
                    | '$'
                    | '#'
                    | '*'
                    | '?'
                    | '<'
                    | '>'
                    | '|'
                    | '`'
                    | '~'
            )
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

/// Parses an endpoint specification in `apple:<list>` or `google:<account>:<list>` format.
pub fn parse_endpoint_spec(spec: &str) -> Result<GroupEndpoint> {
    let trimmed = spec.trim();
    let Some((provider_raw, rest)) = trimmed.split_once(':') else {
        return Err(TaskMeshError::Validation(format!(
            "invalid endpoint spec '{spec}': expected 'apple:<list>' or 'google:<account>:<list>'"
        )));
    };

    match provider_raw {
        "apple" => {
            let list = rest.trim();
            if list.is_empty() {
                return Err(TaskMeshError::Validation(format!(
                    "invalid endpoint spec '{spec}': Apple Reminders list name must not be empty"
                )));
            }
            Ok(GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: list.to_string(),
            })
        }
        "google" => {
            let Some((account, list_raw)) = rest.split_once(':') else {
                return Err(TaskMeshError::Validation(format!(
                    "invalid endpoint spec '{spec}': expected 'google:<account>:<list>'"
                )));
            };
            validate_account_name(account)?;
            let list = list_raw.trim();
            if list.is_empty() {
                return Err(TaskMeshError::Validation(format!(
                    "invalid endpoint spec '{spec}': Google Tasks list name must not be empty"
                )));
            }
            Ok(GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some(account.to_string()),
                list: list.to_string(),
            })
        }
        other => Err(TaskMeshError::Validation(format!(
            "unknown provider '{other}' in endpoint spec '{spec}': expected 'apple:<list>' or 'google:<account>:<list>'"
        ))),
    }
}

/// Formats a group endpoint for CLI output (for example `google:personal [My Tasks]`).
pub fn format_endpoint_label(ep: &GroupEndpoint) -> String {
    format!("{} [{}]", ep.provider_instance_id(), ep.list)
}

/// Selects the config reference for a Google task list (`~default`, unique title, or ID).
#[allow(dead_code)]
pub fn choose_google_list_ref(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    if list.is_default {
        return DEFAULT_GOOGLE_LIST.to_string();
    }
    choose_unique_title_or_id(list, all_lists)
}

/// Selects the config reference for an Apple Reminders list (unique title or ID).
#[allow(dead_code)]
pub fn choose_apple_list_ref(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    choose_unique_title_or_id(list, all_lists)
}

#[allow(dead_code)]
fn choose_unique_title_or_id(list: &RemoteList, all_lists: &[RemoteList]) -> String {
    if !list.title.trim().is_empty()
        && !all_lists
            .iter()
            .any(|other| other.id != list.id && other.title == list.title)
    {
        list.title.clone()
    } else {
        list.id.clone()
    }
}

/// Imports a Google OAuth `client_secret.json` file into the token store without overwriting
/// an existing shared `"default"` slot unless `force_shared` is set.
///
/// Returns the storage slot key used alongside the parsed credentials.
pub fn import_google_client_secret(
    token_store: &dyn TokenStore,
    account: &str,
    secret_path: &Path,
    per_account: bool,
    force_shared: bool,
) -> Result<(String, OAuthClientCredentials)> {
    validate_account_name(account)?;
    if per_account && force_shared {
        return Err(TaskMeshError::Config(
            "cannot combine --per-account-secret and --shared-client-secret".to_string(),
        ));
    }

    let creds = load_client_secret_file(secret_path)?;
    let slot = if force_shared {
        DEFAULT_GOOGLE_ACCOUNT
    } else if per_account {
        account
    } else if token_store
        .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
        .is_none()
    {
        DEFAULT_GOOGLE_ACCOUNT
    } else {
        account
    };

    token_store.save_client_credentials(slot, &creds)?;
    Ok((slot.to_string(), creds))
}

/// Removes a Google account profile from `config` and cleans up its stored token.
///
/// Client credentials are deleted only when `purge_secrets` is `true`. When removing `"default"`
/// while other configured Google accounts remain, the shared `"default"` client credentials are
/// preserved; when removing the final remaining account, orphaned `"default"` client credentials
/// are deleted as well.
pub fn remove_google_account_with_cleanup(
    config: &mut AppConfig,
    token_store: &dyn TokenStore,
    label: &str,
    purge_secrets: bool,
) -> Result<AccountRemovalOutcome> {
    let mut next_config = config.clone();
    next_config.remove_google_account(label)?;

    let removed_token = token_store.load_token(label)?.is_some();
    token_store.delete_token(label)?;

    let mut removed_client_credentials = false;
    let mut preserved_shared_default = false;

    if purge_secrets {
        let remaining_google = next_config.configured_google_accounts();
        if label == DEFAULT_GOOGLE_ACCOUNT && !remaining_google.is_empty() {
            preserved_shared_default = token_store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
                .is_some();
        } else {
            removed_client_credentials = token_store.load_client_credentials(label)?.is_some();
            token_store.delete_client_credentials(label)?;

            if label != DEFAULT_GOOGLE_ACCOUNT && remaining_google.is_empty() {
                if token_store
                    .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
                    .is_some()
                {
                    removed_client_credentials = true;
                }
                token_store.delete_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?;
            }
        }
    }

    *config = next_config;
    Ok(AccountRemovalOutcome {
        removed_token,
        removed_client_credentials,
        preserved_shared_default,
    })
}

/// Loads `config_path` when it exists, or returns `AppConfig::empty()` without writing to disk.
pub fn load_or_init_empty(config_path: &Path) -> Result<AppConfig> {
    if config_path.exists() {
        AppConfig::load_from_path(config_path)
    } else {
        Ok(AppConfig::empty())
    }
}

/// Returns a warning when `group` contains endpoints of only one provider kind while
/// `delete_policy` is directional (`google_to_apple` or `apple_to_google`).
pub fn is_same_kind_directional_delete_warning(
    group: &SyncGroupConfig,
    delete_policy: DeletePolicy,
) -> Option<String> {
    let policy_label = match delete_policy {
        DeletePolicy::GoogleToApple => "google_to_apple",
        DeletePolicy::AppleToGoogle => "apple_to_google",
        DeletePolicy::TwoWay | DeletePolicy::NoDelete => return None,
    };

    let has_google = group
        .endpoints
        .iter()
        .any(|ep| ep.provider == ProviderKind::Google);
    let has_apple = group
        .endpoints
        .iter()
        .any(|ep| ep.provider == ProviderKind::Apple);

    let kind_label = match (has_google, has_apple) {
        (true, false) => "Google",
        (false, true) => "Apple",
        _ => return None,
    };

    Some(format!(
        "group '{}' links only {kind_label} endpoints while sync.delete_policy = '{policy_label}'; directional delete policies apply across Google and Apple providers (consider 'two_way' or 'no_delete')",
        group.id
    ))
}

/// Finds an existing sync group that already binds the same provider instance and list name.
pub fn find_conflicting_group<'a>(
    config: &'a AppConfig,
    candidate: &GroupEndpoint,
    ignore_group_id: Option<&str>,
) -> Option<&'a SyncGroupConfig> {
    let candidate_instance = candidate.provider_instance_id();
    let candidate_list = candidate.list.trim();
    config.groups.iter().find(|group| {
        if ignore_group_id.is_some_and(|ignore| group.id == ignore) {
            return false;
        }
        group.endpoints.iter().any(|ep| {
            ep.provider_instance_id() == candidate_instance && ep.list.trim() == candidate_list
        })
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use taskmesh_core::auth::{MemoryTokenStore, OAuthClientCredentials, OAuthToken, TokenStore};
    use taskmesh_core::config::{
        AppConfig, DEFAULT_GOOGLE_ACCOUNT, DeletePolicy, GoogleAccountConfig, GroupEndpoint,
        SyncGroupConfig,
    };
    use taskmesh_core::model::RemoteList;
    use taskmesh_core::provider::ProviderKind;

    use super::*;

    fn sample_creds(tag: &str) -> OAuthClientCredentials {
        OAuthClientCredentials {
            client_id: format!("client-id-{tag}"),
            client_secret: format!("client-secret-{tag}"),
            auth_uri: Some("https://accounts.google.com/o/oauth2/auth".to_string()),
            token_uri: Some("https://oauth2.googleapis.com/token".to_string()),
            redirect_uris: vec!["http://127.0.0.1".to_string()],
        }
    }

    fn sample_token(tag: &str) -> OAuthToken {
        OAuthToken {
            access_token: format!("access-{tag}"),
            refresh_token: Some(format!("refresh-{tag}")),
            token_type: Some("Bearer".to_string()),
            scope: Some("https://www.googleapis.com/auth/tasks".to_string()),
            expires_at: None,
        }
    }

    fn write_secret_fixture(name: &str, tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "taskmesh-manage-test-{name}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client_secret.json");
        let payload = format!(
            r#"{{"installed":{{"client_id":"client-id-{tag}","client_secret":"client-secret-{tag}","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token","redirect_uris":["http://127.0.0.1"]}}}}"#
        );
        std::fs::write(&path, payload).unwrap();
        path
    }

    #[test]
    fn sanitize_input_path_handles_drag_drop_quotes_escapes_and_tilde() {
        let home = Some(Path::new("/Users/alice"));

        assert_eq!(
            sanitize_input_path("'~/Downloads/client\\ secret.json'\n", home),
            PathBuf::from("/Users/alice/Downloads/client secret.json")
        );
        assert_eq!(
            sanitize_input_path("\"/tmp/my dir/secret.json\"  \r\n", home),
            PathBuf::from("/tmp/my dir/secret.json")
        );
        assert_eq!(
            sanitize_input_path("~/secret.json", home),
            PathBuf::from("/Users/alice/secret.json")
        );
        assert_eq!(
            sanitize_input_path("~/secret.json", None),
            PathBuf::from("~/secret.json")
        );
        assert_eq!(
            sanitize_input_path("  /tmp/drag\\ and\\ drop.json \n", home),
            PathBuf::from("/tmp/drag and drop.json")
        );
        assert_eq!(
            sanitize_input_path("~", home),
            PathBuf::from("/Users/alice")
        );
        assert_eq!(sanitize_input_path("   \n", home), PathBuf::new());
    }

    #[test]
    fn parse_endpoint_spec_supports_colons_spaces_and_cyrillic() {
        assert_eq!(
            parse_endpoint_spec("apple:Покупки: Дом").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Apple,
                account: None,
                list: "Покупки: Дом".to_string(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("google:work:Project: Q4").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some("work".to_string()),
                list: "Project: Q4".to_string(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("google:personal:~default").unwrap(),
            GroupEndpoint {
                provider: ProviderKind::Google,
                account: Some("personal".to_string()),
                list: "~default".to_string(),
            }
        );

        for invalid in [
            "",
            "apple",
            "apple:",
            "apple:   ",
            "google",
            "google:work",
            "google:work:",
            "google:work:   ",
            "google::Tasks",
            "google:Work:Tasks",
            "google:bad/name:Tasks",
            "todoist:Inbox",
        ] {
            assert!(
                parse_endpoint_spec(invalid).is_err(),
                "expected error for endpoint spec '{invalid}'"
            );
        }
    }

    #[test]
    fn choose_list_ref_handles_default_unique_and_duplicate_titles() {
        let google_lists = vec![
            RemoteList {
                id: "g-default".to_string(),
                title: "My Tasks".to_string(),
                is_default: true,
            },
            RemoteList {
                id: "g-unique".to_string(),
                title: "Unique List".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "g-dup-1".to_string(),
                title: "Dup".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "g-dup-2".to_string(),
                title: "Dup".to_string(),
                is_default: false,
            },
        ];

        assert_eq!(
            choose_google_list_ref(&google_lists[0], &google_lists),
            "~default"
        );
        assert_eq!(
            choose_google_list_ref(&google_lists[1], &google_lists),
            "Unique List"
        );
        assert_eq!(
            choose_google_list_ref(&google_lists[2], &google_lists),
            "g-dup-1"
        );

        let apple_lists = vec![
            RemoteList {
                id: "cal-unique".to_string(),
                title: "Reminders".to_string(),
                is_default: true,
            },
            RemoteList {
                id: "cal-dup-1".to_string(),
                title: "Shared".to_string(),
                is_default: false,
            },
            RemoteList {
                id: "cal-dup-2".to_string(),
                title: "Shared".to_string(),
                is_default: false,
            },
        ];

        assert_eq!(
            choose_apple_list_ref(&apple_lists[0], &apple_lists),
            "Reminders"
        );
        assert_eq!(
            choose_apple_list_ref(&apple_lists[1], &apple_lists),
            "cal-dup-1"
        );
    }

    #[test]
    fn import_google_client_secret_protects_shared_default() {
        let store = MemoryTokenStore::new();
        let secret_a = write_secret_fixture("a", "a");
        let secret_b = write_secret_fixture("b", "b");
        let secret_c = write_secret_fixture("c", "c");

        let (slot1, creds1) =
            import_google_client_secret(&store, "personal", &secret_a, false, false).unwrap();
        assert_eq!(slot1, DEFAULT_GOOGLE_ACCOUNT);
        assert_eq!(creds1.client_id, "client-id-a");
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );
        assert!(store.load_client_credentials("personal").unwrap().is_none());

        let (slot2, creds2) =
            import_google_client_secret(&store, "work", &secret_b, false, false).unwrap();
        assert_eq!(slot2, "work");
        assert_eq!(creds2.client_id, "client-id-b");
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );
        assert_eq!(
            store
                .load_client_credentials("work")
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-b"
        );

        let (slot3, _) =
            import_google_client_secret(&store, "work", &secret_c, false, true).unwrap();
        assert_eq!(slot3, DEFAULT_GOOGLE_ACCOUNT);
        assert_eq!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-c"
        );

        let fresh_store = MemoryTokenStore::new();
        let (slot4, _) =
            import_google_client_secret(&fresh_store, "personal", &secret_a, true, false).unwrap();
        assert_eq!(slot4, "personal");
        assert!(
            fresh_store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fresh_store
                .load_client_credentials("personal")
                .unwrap()
                .unwrap()
                .client_id,
            "client-id-a"
        );

        assert!(
            import_google_client_secret(&fresh_store, "personal", &secret_a, true, true).is_err()
        );

        let _ = std::fs::remove_dir_all(secret_a.parent().unwrap());
        let _ = std::fs::remove_dir_all(secret_b.parent().unwrap());
        let _ = std::fs::remove_dir_all(secret_c.parent().unwrap());
    }

    #[test]
    fn remove_google_account_with_cleanup_preserves_shared_default() {
        let mut config = AppConfig::empty();
        config
            .add_google_account(DEFAULT_GOOGLE_ACCOUNT, GoogleAccountConfig::default())
            .unwrap();
        config
            .add_google_account("work", GoogleAccountConfig::default())
            .unwrap();

        let store = MemoryTokenStore::new();
        store
            .save_client_credentials(DEFAULT_GOOGLE_ACCOUNT, &sample_creds("shared"))
            .unwrap();
        store
            .save_token(DEFAULT_GOOGLE_ACCOUNT, &sample_token("default"))
            .unwrap();
        store.save_token("work", &sample_token("work")).unwrap();

        let outcome =
            remove_google_account_with_cleanup(&mut config, &store, DEFAULT_GOOGLE_ACCOUNT, true)
                .unwrap();
        assert_eq!(
            outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: false,
                preserved_shared_default: true,
            }
        );
        assert!(
            !config
                .providers
                .google
                .accounts
                .contains_key(DEFAULT_GOOGLE_ACCOUNT)
        );
        assert!(store.load_token(DEFAULT_GOOGLE_ACCOUNT).unwrap().is_none());
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_some()
        );

        let last_outcome =
            remove_google_account_with_cleanup(&mut config, &store, "work", true).unwrap();
        assert_eq!(
            last_outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: true,
                preserved_shared_default: false,
            }
        );
        assert!(store.load_token("work").unwrap().is_none());
        assert!(
            store
                .load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn remove_google_account_blocks_referenced_account_and_keeps_secrets_without_purge() {
        let mut config = AppConfig::empty();
        config
            .add_google_account("personal", GoogleAccountConfig::default())
            .unwrap();
        config
            .add_group(SyncGroupConfig {
                id: "p-link".to_string(),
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
            })
            .unwrap();

        let store = MemoryTokenStore::new();
        store
            .save_token("personal", &sample_token("personal"))
            .unwrap();
        store
            .save_client_credentials("personal", &sample_creds("personal"))
            .unwrap();

        assert!(remove_google_account_with_cleanup(&mut config, &store, "personal", true).is_err());
        assert!(store.load_token("personal").unwrap().is_some());
        assert!(store.load_client_credentials("personal").unwrap().is_some());

        config.remove_group("p-link").unwrap();
        let outcome =
            remove_google_account_with_cleanup(&mut config, &store, "personal", false).unwrap();
        assert_eq!(
            outcome,
            AccountRemovalOutcome {
                removed_token: true,
                removed_client_credentials: false,
                preserved_shared_default: false,
            }
        );
        assert!(store.load_token("personal").unwrap().is_none());
        assert!(store.load_client_credentials("personal").unwrap().is_some());
    }

    #[test]
    fn same_kind_directional_delete_warning_flags_google_and_apple_pairs() {
        let google_pair = SyncGroupConfig {
            id: "g-pair".to_string(),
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
                    list: "~default".to_string(),
                },
            ],
        };
        let apple_pair = SyncGroupConfig {
            id: "a-pair".to_string(),
            only_scheduled: false,
            include_completed: true,
            endpoints: vec![
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "A".to_string(),
                },
                GroupEndpoint {
                    provider: ProviderKind::Apple,
                    account: None,
                    list: "B".to_string(),
                },
            ],
        };
        let mixed = SyncGroupConfig {
            id: "mixed".to_string(),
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
        };

        for policy in [DeletePolicy::GoogleToApple, DeletePolicy::AppleToGoogle] {
            assert!(is_same_kind_directional_delete_warning(&google_pair, policy).is_some());
            assert!(is_same_kind_directional_delete_warning(&apple_pair, policy).is_some());
            assert!(is_same_kind_directional_delete_warning(&mixed, policy).is_none());
        }
        for policy in [DeletePolicy::TwoWay, DeletePolicy::NoDelete] {
            assert!(is_same_kind_directional_delete_warning(&google_pair, policy).is_none());
            assert!(is_same_kind_directional_delete_warning(&apple_pair, policy).is_none());
            assert!(is_same_kind_directional_delete_warning(&mixed, policy).is_none());
        }
    }

    #[test]
    fn find_conflicting_group_and_format_endpoint_label() {
        let ep_google = GroupEndpoint {
            provider: ProviderKind::Google,
            account: Some("personal".to_string()),
            list: "My Tasks".to_string(),
        };
        let ep_apple = GroupEndpoint {
            provider: ProviderKind::Apple,
            account: None,
            list: "Personal".to_string(),
        };
        assert_eq!(
            format_endpoint_label(&ep_google),
            "google:personal [My Tasks]"
        );
        assert_eq!(format_endpoint_label(&ep_apple), "apple [Personal]");

        let mut config = AppConfig::empty();
        config
            .add_group(SyncGroupConfig {
                id: "personal".to_string(),
                only_scheduled: false,
                include_completed: true,
                endpoints: vec![ep_google.clone(), ep_apple],
            })
            .unwrap();

        assert_eq!(
            find_conflicting_group(&config, &ep_google, None).map(|g| g.id.as_str()),
            Some("personal")
        );
        assert!(find_conflicting_group(&config, &ep_google, Some("personal")).is_none());
    }

    #[test]
    fn load_or_init_empty_returns_empty_without_creating_missing_file() {
        let dir = std::env::temp_dir().join(format!(
            "taskmesh-manage-load-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("config.toml");

        let empty = load_or_init_empty(&path).unwrap();
        assert!(empty.groups.is_empty());
        assert!(!path.exists());

        empty.save_to_path(&path).unwrap();
        let loaded = load_or_init_empty(&path).unwrap();
        assert_eq!(loaded, empty);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
