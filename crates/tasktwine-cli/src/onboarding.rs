//! Interactive 5-step onboarding wizard for first-time setup and reconfiguration.

use std::fs;
use std::path::Path;

use tasktwine_core::error::Result;
use tasktwine_core::provider::ProviderKind;
use tasktwine_service::manage;
use tasktwine_service::paths::AppPaths;
use tasktwine_service::platform::{self, BinarySigningInfo};
use tasktwine_service::service;

use crate::interactive::{self, MenuOption, PromptOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialSyncChoice {
    FullNow,
    DryRunFirst,
    Skip,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullDiskAccessAction {
    OpenAndReveal,
    Recheck,
    Continue,
}

/// Runs the 5-step interactive onboarding wizard.
///
/// Pressing `Ctrl-C` exits cleanly with `Ok(())` without writing partial config edits.
pub(crate) async fn run(paths: &AppPaths, explicit_config: Option<&Path>) -> Result<()> {
    match run_outcome(paths, explicit_config).await? {
        PromptOutcome::Value(()) | PromptOutcome::Back | PromptOutcome::Exit => Ok(()),
    }
}

pub(crate) async fn run_outcome(
    paths: &AppPaths,
    explicit_config: Option<&Path>,
) -> Result<PromptOutcome<()>> {
    interactive::init_prompt_style();

    let mut config = manage::load_or_init_empty(&paths.config_path)?;
    let existing_config = paths.config_path.exists();

    // Step 1: Welcome, directories, and informational binary signing check.
    println!("Step 1/5: TaskTwine Setup");
    println!();
    if existing_config {
        println!(
            "Merging into existing configuration: {}",
            paths.config_path.display()
        );
    } else {
        println!("Configuration path: {}", paths.config_path.display());
    }
    fs::create_dir_all(&paths.data_dir)?;
    fs::create_dir_all(&paths.log_dir)?;
    println!("Data directory: {}", paths.data_dir.display());
    println!("Log directory: {}", paths.log_dir.display());
    print_binary_signing_info();

    // Step 2: Provider-agnostic account connection loop.
    println!();
    println!("Step 2/5: Connect accounts");
    let mut connected_any = !config.configured_google_accounts().is_empty()
        || config.uses_provider(ProviderKind::Apple);
    let mut ask_before_add = connected_any;
    loop {
        if ask_before_add {
            match interactive::prompt_confirm("Add an account?", false)? {
                PromptOutcome::Value(true) => {}
                PromptOutcome::Value(false) | PromptOutcome::Back => break,
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            }
        }
        ask_before_add = false;

        match interactive::run_add_account_outcome(paths, &mut config).await? {
            PromptOutcome::Value(_) => {
                connected_any = true;
                match interactive::prompt_confirm("Connect another account?", false)? {
                    PromptOutcome::Value(true) => continue,
                    PromptOutcome::Value(false) | PromptOutcome::Back => break,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            PromptOutcome::Back => {
                let prompt = if connected_any {
                    "Continue to sync link setup?"
                } else {
                    "No account connected yet. Continue to sync link setup anyway?"
                };
                match interactive::prompt_confirm(prompt, connected_any)? {
                    PromptOutcome::Value(true) => break,
                    PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                    PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                }
            }
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }

    // Step 3: Shared sync-link builder loop.
    println!();
    println!("Step 3/5: Configure sync links");
    loop {
        if !config.groups.is_empty() {
            match interactive::prompt_confirm("Add another sync link?", false)? {
                PromptOutcome::Value(true) => {}
                PromptOutcome::Value(false) | PromptOutcome::Back => break,
                PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
            }
        }

        match interactive::run_link_builder_outcome(paths, &mut config, explicit_config).await? {
            PromptOutcome::Value(true) => continue,
            PromptOutcome::Value(false) | PromptOutcome::Back => {
                if config.groups.is_empty() {
                    match interactive::prompt_confirm(
                        "No sync link created yet. Exit setup to finish later?",
                        false,
                    )? {
                        PromptOutcome::Value(true) => {
                            println!("Setup paused. Run 'tasktwine setup' when ready to continue.");
                            return Ok(PromptOutcome::Back);
                        }
                        PromptOutcome::Value(false) | PromptOutcome::Back => continue,
                        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                    }
                } else {
                    break;
                }
            }
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }

    // Step 4: macOS Full Disk Access check (only when Apple Reminders is used).
    println!();
    println!("Step 4/5: Apple Reminders subtask access (optional)");
    match run_full_disk_access_step(&config)? {
        PromptOutcome::Value(()) | PromptOutcome::Back => {}
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    }

    // Step 5: Initial full sync and LaunchAgent install/restart prompt.
    println!();
    println!("Step 5/5: Initial sync & background service");
    match run_initial_sync_step(paths).await? {
        PromptOutcome::Value(()) | PromptOutcome::Back => {}
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    }

    match run_launch_agent_step(explicit_config)? {
        PromptOutcome::Value(()) | PromptOutcome::Back => {}
        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
    }

    println!();
    if let Err(err) = crate::cmd_status(paths, explicit_config) {
        eprintln!("warning: could not print final status: {err}");
    }
    Ok(PromptOutcome::Value(()))
}

fn print_binary_signing_info() {
    if !platform::capabilities().supports_code_signing_checks {
        return;
    }

    match std::env::current_exe() {
        Ok(exe) => {
            match platform::inspect_binary_signing(&exe) {
                BinarySigningInfo::Signed { summary } => {
                    println!("Binary signing: signed ({summary})");
                }
                BinarySigningInfo::AdHoc => {
                    println!("Binary signing: ad-hoc signed (re-run codesign after rebuilds)");
                }
                BinarySigningInfo::Unsigned => {
                    println!("Binary signing: unsigned (macOS TCC prompts may repeat)");
                }
                BinarySigningInfo::Unknown(detail) => {
                    println!("Binary signing: unknown ({detail})");
                }
                BinarySigningInfo::Unsupported => {}
            }
            match platform::has_embedded_info_plist(&exe) {
                Ok(true) => println!("Embedded Info.plist: present"),
                Ok(false) => println!("Embedded Info.plist: missing"),
                Err(err) => println!("Embedded Info.plist: unknown ({err})"),
            }
        }
        Err(err) => println!("Binary signing: could not determine executable path ({err})"),
    }
}

fn run_full_disk_access_step(
    config: &tasktwine_core::config::AppConfig,
) -> Result<PromptOutcome<()>> {
    #[cfg(target_os = "macos")]
    {
        use tasktwine_service::platform::SubtasksProbeState;

        if !config.uses_provider(ProviderKind::Apple) {
            println!("Skipped (no configured sync link uses Apple Reminders).");
            return Ok(PromptOutcome::Value(()));
        }

        loop {
            match platform::probe_subtasks_state(None) {
                SubtasksProbeState::Available { readable_dbs } => {
                    println!(
                        "[OK] Apple Reminders subtasks SQLite store readable ({readable_dbs} database(s))."
                    );
                    return Ok(PromptOutcome::Value(()));
                }
                SubtasksProbeState::PermissionDenied { path, detail } => {
                    println!(
                        "Full Disk Access is currently denied for '{}': {detail}.",
                        path.display()
                    );
                    println!(
                        "Full Disk Access is optional: without it, TaskTwine syncs reminders in flat mode without subtask hierarchy."
                    );
                    println!(
                        "macOS TCC checks Full Disk Access for your terminal app during CLI runs, and for the tasktwine binary itself when running under LaunchAgent."
                    );

                    let options = vec![
                        MenuOption::new(
                            FullDiskAccessAction::OpenAndReveal,
                            "Open Full Disk Access settings & reveal binary in Finder",
                        ),
                        MenuOption::new(FullDiskAccessAction::Recheck, "Re-check access"),
                        MenuOption::new(
                            FullDiskAccessAction::Continue,
                            "Continue (binary added for background service / flat mode)",
                        ),
                    ];
                    match interactive::prompt_select("Full Disk Access:", options)? {
                        PromptOutcome::Value(FullDiskAccessAction::OpenAndReveal) => {
                            interactive::open_fda_and_reveal_binary();
                        }
                        PromptOutcome::Value(FullDiskAccessAction::Recheck) => continue,
                        PromptOutcome::Value(FullDiskAccessAction::Continue)
                        | PromptOutcome::Back => return Ok(PromptOutcome::Value(())),
                        PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
                    }
                }
                SubtasksProbeState::Unavailable { detail } => {
                    println!(
                        "Apple Reminders subtasks store unavailable ({detail}). Continuing in flat mode."
                    );
                    return Ok(PromptOutcome::Value(()));
                }
                SubtasksProbeState::Unsupported => {
                    println!("Skipped (macOS-only step).");
                    return Ok(PromptOutcome::Value(()));
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = config;
        println!("Skipped (macOS-only step).");
        Ok(PromptOutcome::Value(()))
    }
}

async fn run_initial_sync_step(paths: &AppPaths) -> Result<PromptOutcome<()>> {
    loop {
        let options = vec![
            MenuOption::new(InitialSyncChoice::FullNow, "Run full sync now"),
            MenuOption::new(InitialSyncChoice::DryRunFirst, "Dry-run preview first"),
            MenuOption::new(InitialSyncChoice::Skip, "Skip"),
        ];

        match interactive::prompt_select("Initial full sync:", options)? {
            PromptOutcome::Value(InitialSyncChoice::FullNow) => {
                if let Err(err) = crate::cmd_sync(paths, true, false, false, None).await {
                    eprintln!("error: initial sync failed: {err}");
                }
                return Ok(PromptOutcome::Value(()));
            }
            PromptOutcome::Value(InitialSyncChoice::DryRunFirst) => {
                if let Err(err) = crate::cmd_sync(paths, true, true, false, None).await {
                    eprintln!("error: dry-run failed: {err}");
                }
                continue;
            }
            PromptOutcome::Value(InitialSyncChoice::Skip) | PromptOutcome::Back => {
                return Ok(PromptOutcome::Value(()));
            }
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }
}

fn run_launch_agent_step(explicit_config: Option<&Path>) -> Result<PromptOutcome<()>> {
    let status = match service::service_status(explicit_config) {
        Ok(status) => status,
        Err(err) => {
            eprintln!("warning: could not inspect background service status: {err}");
            return Ok(PromptOutcome::Value(()));
        }
    };
    if !status.available {
        return Ok(PromptOutcome::Value(()));
    }
    let manager = platform::capabilities().service_manager_name;

    if status.loaded {
        match interactive::prompt_confirm("Restart background service to apply changes?", true)? {
            PromptOutcome::Value(true) => match service::service_start(explicit_config) {
                Ok(()) => println!("Restarted {manager} '{}'", status.label),
                Err(err) => eprintln!("error: could not restart {manager}: {err}"),
            },
            PromptOutcome::Value(false) | PromptOutcome::Back => {}
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    } else if status.installed {
        match interactive::prompt_confirm("Start background service now?", true)? {
            PromptOutcome::Value(true) => match service::service_start(explicit_config) {
                Ok(()) => println!("Started {manager} '{}'", status.label),
                Err(err) => eprintln!("error: could not start {manager}: {err}"),
            },
            PromptOutcome::Value(false) | PromptOutcome::Back => {}
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    } else {
        match interactive::prompt_confirm(
            "Install and start background service (LaunchAgent)?",
            true,
        )? {
            PromptOutcome::Value(true) => {
                let exe = match std::env::current_exe() {
                    Ok(path) => path,
                    Err(err) => {
                        eprintln!("error: could not locate current executable: {err}");
                        return Ok(PromptOutcome::Value(()));
                    }
                };
                match service::service_install(explicit_config, Some(&exe)) {
                    Ok(plist_path) => println!(
                        "Installed {manager} '{}' at {}",
                        status.label,
                        plist_path.display()
                    ),
                    Err(err) => eprintln!("error: could not install {manager}: {err}"),
                }
            }
            PromptOutcome::Value(false) | PromptOutcome::Back => {}
            PromptOutcome::Exit => return Ok(PromptOutcome::Exit),
        }
    }
    Ok(PromptOutcome::Value(()))
}
