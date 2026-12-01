#![cfg_attr(windows, windows_subsystem = "windows")]
mod app;
mod dependencies;
mod guided_config;
mod icon;
mod native_editor;
mod path_display;
mod port_forward;
mod preferences;
mod single_instance;
#[cfg(windows)]
mod tray;
mod updater;
mod wakeup;
mod widgets;
mod workspace;

fn apply_update_arg() -> Option<std::path::PathBuf> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--apply-update" {
            return args.next().map(std::path::PathBuf::from);
        }
    }
    None
}

fn main() -> eframe::Result {
    proxy_runtime::init_local_offset();
    if let Some(plan_path) = apply_update_arg() {
        if let Err(e) = updater::apply_update_from_plan(&plan_path) {
            eprintln!("Apply update failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let root = proxy_supervisor::ipc::data_arg().expect("Valid data directory");
    std::fs::create_dir_all(&root).expect("Writable data directory");
    let root = std::fs::canonicalize(root).expect("Data directory");
    if std::env::args_os().any(|a| a == "--supervisor") {
        let runtime = tokio::runtime::Runtime::new().expect("Runtime");
        if let Err(e) = runtime.block_on(proxy_supervisor::ipc::serve(&root)) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let background = cfg!(windows) && std::env::args_os().any(|a| a == "--background");
    #[cfg(windows)]
    let (_instance_guard, activation) =
        match single_instance::acquire_or_activate(&root, background) {
            Ok(Some(guard)) => {
                let activation = guard.activation();
                (guard, Some(activation))
            }
            Ok(None) => return Ok(()),
            Err(e) => {
                eprintln!("GUI single-instance check failed: {e}");
                std::process::exit(1);
            }
        };
    #[cfg(not(windows))]
    let activation: Option<single_instance::ActivationHandle> = None;
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([760.0, 500.0])
            .with_icon(std::sync::Arc::new(icon::application()))
            .with_visible(!background),
        ..Default::default()
    };
    eframe::run_native(
        "Proxy Pilot",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, root, background, activation)))),
    )
}
