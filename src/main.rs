use velox::app::app::App;
use velox::cli::CliOptions;
use velox::config;
use velox::ipc;

fn main() {
    velox::diagnostics::StartupProfiler::start();
    env_logger::init();

    let mut cli_opts = CliOptions::parse();

    if let Some(ref b) = cli_opts.backend {
        // SAFETY: Single-threaded process start before any threads or event loops are spawned.
        unsafe {
            std::env::set_var("VELOX_BACKEND", b);
        }
    }

    if cli_opts.banner {
        CliOptions::print_banner();
        return;
    }

    if cli_opts.help {
        CliOptions::print_help();
        return;
    }

    if cli_opts.version {
        CliOptions::print_version();
        return;
    }

    // Load user configuration with resilient diagnostics
    let (config, diagnostics, config_path) = config::loader::load_with_diagnostics();
    velox::diagnostics::StartupProfiler::mark("config_loaded");

    if cli_opts.doc {
        velox::diagnostics::run_diagnostics(&config, &diagnostics, config_path.as_deref());
        return;
    }

    for diag in &diagnostics {
        let path_str = config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "config.toml".to_string());
        match diag.severity {
            config::loader::DiagnosticSeverity::Error => {
                log::error!("Config Error [{}]: {}", path_str, diag);
                eprintln!("Velox Config Error [{}]: {}", path_str, diag);
            }
            config::loader::DiagnosticSeverity::Warning => {
                log::warn!("Config Warning [{}]: {}", path_str, diag);
                eprintln!("Velox Config Warning [{}]: {}", path_str, diag);
            }
        }
    }

    let single_instance = cli_opts.single_instance || config.single_instance.unwrap_or(true);

    if single_instance || cli_opts.is_msg_create_window {
        let cwd = cli_opts
            .working_directory
            .clone()
            .or_else(|| config.working_directory())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            });
        let ipc_msg = ipc::IpcMessage::CreateWindow {
            working_directory: cwd,
            command: cli_opts.command.clone(),
            title: cli_opts.title.clone(),
            hold: Some(cli_opts.hold),
        };

        if ipc::send_ipc_message(&ipc_msg).is_ok() {
            if cli_opts.is_msg_create_window {
                println!("Created new window in running single-process Velox instance.");
            }
            return;
        } else if cli_opts.is_msg_create_window {
            eprintln!("Error: Could not connect to running Velox single-process instance.");
            std::process::exit(1);
        }
    }

    cli_opts.single_instance = single_instance;

    // Capture/clear startup env vars and seed XCURSOR_* once while single-threaded,
    // only when this invocation is actually launching a GUI window.
    velox::window::desktop::init_startup_env();
    velox::diagnostics::StartupProfiler::mark("startup_env_ready");

    log::info!(
        "Initialized Velox with native pure-Rust zero-C-libraries display backend and CPU software renderer."
    );

    let mut app = match App::new_with_config_and_path(cli_opts, config, diagnostics, config_path) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("Error: Failed to initialize display backend: {}", e);
            eprintln!(
                "Note: Velox requires a running graphical session (Wayland or X11).\nEnsure WAYLAND_DISPLAY or DISPLAY is set in your environment."
            );
            #[cfg(target_os = "linux")]
            if !std::io::IsTerminal::is_terminal(&std::io::stderr()) {
                let _ = std::process::Command::new("notify-send")
                    .arg("Velox Terminal Error")
                    .arg(format!(
                        "Failed to initialize display backend: {e}\nEnsure WAYLAND_DISPLAY or DISPLAY is set."
                    ))
                    .spawn();
            }
            std::process::exit(1);
        }
    };
    if let Err(e) = app.run() {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}
