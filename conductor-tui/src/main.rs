mod action;
mod app;
mod background;
mod config;
mod event;
mod input;
mod notify;
mod state;
mod theme;
mod ui;

#[cfg(test)]
mod test_support;

use anyhow::Result;

use conductor_core::Conductor;
use config::{ensure_tui_dirs, load_tui_config};
use theme::Theme;

fn main() -> Result<()> {
    // A script step's `"$RUNKON_EVENT" …` of a run this TUI started is this binary under the name
    // `runkon-event` (#4616): it only reports the event.
    if let Some(code) = conductor_core::workflow::event_command::run_if_called_as_event_command() {
        std::process::exit(code);
    }

    // First, while this is the only thread: it can change the environment.
    conductor_core::config::drop_redundant_db_path_env();
    conductor_core::build_info::init(conductor_core::git_build_info!());

    // Handled before touching the terminal; `conductor dev reinstall` uses it.
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("conductor-tui {}", conductor_core::long_version!());
        return Ok(());
    }

    // Install panic hook that restores terminal before printing panic info
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ratatui::restore();
        original_hook(info);
    }));

    // Tracing is opt-in: only install a subscriber when RUST_LOG is set. Writes
    // to stderr — not stdout, the tracing_subscriber default — so ratatui's
    // stdout-based rendering stays intact and `2>conductor.log` (see trace.sh)
    // captures the traces. Without `with_writer(stderr)`, log lines bleed
    // through the TUI display.
    if std::env::var("RUST_LOG").is_ok() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .with_target(false)
            .init();
    }

    // Before any run starts: the command its script steps report through (#4616).
    if let Ok(exe) = std::env::current_exe() {
        conductor_core::workflow::event_command::set_up_event_command(
            exe,
            conductor_core::config::conductor_dir().clone(),
        );
    }

    let conductor = Conductor::open()?;
    let _process_guard = conductor_core::process_registry::register_or_warn(
        conductor_core::process_registry::ProcessKind::Tui,
    );

    let tui_config = load_tui_config()?;
    // ensure_tui_dirs must run before Theme::from_name so custom themes can be found.
    ensure_tui_dirs()?;

    let theme = match tui_config.theme.as_deref() {
        Some(name) => Theme::from_name(name).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        }),
        None => Theme::default(),
    };

    let mut terminal = ratatui::init();
    let result =
        app::App::new(conductor.conn, conductor.config, tui_config, theme).run(&mut terminal);
    ratatui::restore();

    result
}

#[cfg(test)]
conductor_core::isolate_test_home!();
