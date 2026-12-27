//! Entry point for the TaskTwine GPUI desktop application.

mod modals;
mod runtime;
mod state;
mod theme;
mod views;
mod workspace;

use std::ffi::OsString;
use std::path::PathBuf;

use gpui_kit::{App, AppContext, TaskExt};
use tasktwine_service::paths::AppPaths;

use crate::runtime::AppRuntime;
use crate::workspace::{Quit, WorkspaceView, app_menus, register_keybindings};

fn parse_config_arg<I>(args: I) -> Result<Option<PathBuf>, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut config_path: Option<PathBuf> = None;
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            let value = iter
                .next()
                .ok_or_else(|| "missing value after --config".to_string())?;
            config_path = Some(PathBuf::from(value));
        } else if let Some(text) = arg.to_str()
            && let Some(value) = text.strip_prefix("--config=")
        {
            if value.is_empty() {
                return Err("missing path in --config=<PATH>".to_string());
            }
            config_path = Some(PathBuf::from(value));
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }
    Ok(config_path)
}

fn open_workspace_window(
    paths: AppPaths,
    explicit_config: Option<PathBuf>,
    runtime: AppRuntime,
    cx: &mut App,
) {
    let options = WorkspaceView::window_options(cx);
    gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| WorkspaceView::new(paths, explicit_config, runtime, window, cx))
    })
    .detach_and_log_err(cx);
    cx.activate(true);
}

fn main() {
    let explicit_config = match parse_config_arg(std::env::args_os()) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("tasktwine-gui: {err}");
            std::process::exit(2);
        }
    };
    let paths = match AppPaths::resolve(explicit_config.as_deref()) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("tasktwine-gui: failed to resolve paths: {err}");
            std::process::exit(1);
        }
    };
    let runtime = match AppRuntime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("tasktwine-gui: failed to initialize Tokio runtime: {err}");
            std::process::exit(1);
        }
    };

    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    let reopen_paths = paths.clone();
    let reopen_explicit_config = explicit_config.clone();
    let reopen_runtime = runtime.clone();

    app.on_reopen(move |cx| {
        if cx.windows().is_empty() {
            open_workspace_window(
                reopen_paths.clone(),
                reopen_explicit_config.clone(),
                reopen_runtime.clone(),
                cx,
            );
        } else {
            cx.activate(true);
        }
    });

    app.run(move |cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
        cx.set_menus(app_menus());

        let quit_runtime = runtime.clone();
        cx.on_action(move |_: &Quit, cx| {
            quit_runtime.cancel_active_oauth();
            cx.quit();
        });

        let shutdown_runtime = runtime.clone();
        cx.on_app_quit(move |_| {
            shutdown_runtime.cancel_active_oauth();
            async {}
        })
        .detach();

        open_workspace_window(paths, explicit_config, runtime, cx);
    });
}
