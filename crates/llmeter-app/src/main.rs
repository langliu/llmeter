mod app;
mod assets;
mod currency;
mod i18n;
mod limit_store;
mod menu_bar;
mod panel;
mod shell;
mod single_instance;
mod state;
mod theme;
mod views;

rust_i18n::i18n!("locales", fallback = "en");

use anyhow::{Context, Result};
use gpui::App;
use llmeter_collector::{Collector, hooks};
use llmeter_core::Provider;
use llmeter_storage::Database;
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    match parse_command()? {
        CliCommand::Notify(provider) => {
            hooks::emit_signal(provider)?;
            return Ok(());
        }
        CliCommand::FullRescan => {
            let data_dir = prepare_data_dir()?;
            // A rescan rewrites every source while the resident app syncs the
            // same files; two writers make the totals jump up and down.
            if let single_instance::Acquire::AlreadyRunning =
                single_instance::Instance::acquire(&data_dir)?
            {
                return Err(anyhow::anyhow!(
                    "LLMeter is running; quit it before a full rescan"
                ));
            }
            let database = Database::open(data_dir.join("llmeter.db"))?;
            if let Err(error) =
                llmeter_collector::pricing::refresh_pricing(data_dir.join("cache"), None)
            {
                eprintln!("pricing refresh failed: {error}");
            }
            let collector = Collector::new(database);
            let result = collector.full_rescan()?;
            println!(
                "full rescan: files={}, events={}, inserted={}, tokens={}",
                result.files_scanned,
                result.events_seen,
                result.events_inserted,
                result.tokens_added
            );
            for warning in result.warnings {
                eprintln!("warning: {warning}");
            }
            return Ok(());
        }
        CliCommand::Hook { action, provider } => {
            let executable = std::env::current_exe()?;
            let status = match (action, provider) {
                (HookAction::Install, Provider::Codex) => hooks::install_codex_hook(&executable)?,
                (HookAction::Install, Provider::Claude) => hooks::install_claude_hook(&executable)?,
                (HookAction::Uninstall, Provider::Codex) => hooks::uninstall_codex_hook()?,
                (HookAction::Uninstall, Provider::Claude) => hooks::uninstall_claude_hook()?,
                (HookAction::Status, Provider::Codex) => hooks::codex_hook_status()?,
                (HookAction::Status, Provider::Claude) => hooks::claude_hook_status()?,
                (_, unsupported) => {
                    return Err(anyhow::anyhow!(
                        "hooks are currently available for Codex and Claude Code, not {unsupported}"
                    ));
                }
            };
            println!(
                "hook {}: installed={}, conflict={}, {}",
                provider, status.installed, status.conflict, status.detail
            );
            return Ok(());
        }
        CliCommand::Open => {}
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("llmeter=info")),
        )
        .with_target(false)
        .compact()
        .init();

    let data_dir = prepare_data_dir()?;
    // The resident process owns the database. Launching again (Finder, Dock,
    // `llmeter open`) only brings its window back instead of starting a
    // second collector over the same files.
    let instance = match single_instance::Instance::acquire(&data_dir) {
        Ok(single_instance::Acquire::Owner(instance)) => Some(instance),
        Ok(single_instance::Acquire::AlreadyRunning) => {
            tracing::info!("LLMeter is already running; asking it to show its window");
            return Ok(());
        }
        Err(error) => {
            tracing::warn!("could not claim the data directory: {error}");
            None
        }
    };
    let database = Database::open(data_dir.join("llmeter.db"))?;
    let collector = Collector::new(database);

    let application = gpui_platform::application().with_assets(assets::Assets);
    // Clicking the Dock icon brings the window back instead of doing
    // nothing while the app is resident in the menu bar.
    application.on_reopen(shell::AppShell::reopen);
    application.run(move |cx: &mut App| {
        gpui_component::init(cx);
        shell::AppShell::init(cx, collector, instance);
        let shell = cx.global::<shell::AppShellGlobal>().0.clone();
        shell.update(cx, |shell, cx| shell.open_window(None, cx));
    });
    Ok(())
}

enum CliCommand {
    Open,
    Notify(Provider),
    FullRescan,
    Hook {
        action: HookAction,
        provider: Provider,
    },
}

enum HookAction {
    Install,
    Uninstall,
    Status,
}

fn parse_command() -> Result<CliCommand> {
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next() else {
        return Ok(CliCommand::Open);
    };
    if command == "rescan" {
        if args.next().is_some() {
            return Err(anyhow::anyhow!("rescan does not accept arguments"));
        }
        return Ok(CliCommand::FullRescan);
    }
    if command == "hook" {
        let action = match args.next().as_deref() {
            Some("install") => HookAction::Install,
            Some("uninstall") => HookAction::Uninstall,
            Some("status") => HookAction::Status,
            Some(other) => return Err(anyhow::anyhow!("unknown hook action: {other}")),
            None => {
                return Err(anyhow::anyhow!(
                    "hook requires install, uninstall, or status"
                ));
            }
        };
        if args.next().as_deref() != Some("--provider") {
            return Err(anyhow::anyhow!("hook requires --provider"));
        }
        let provider = args
            .next()
            .context("--provider requires a value")?
            .parse::<Provider>()
            .map_err(anyhow::Error::msg)?;
        if args.next().is_some() {
            return Err(anyhow::anyhow!("unknown hook argument"));
        }
        return Ok(CliCommand::Hook { action, provider });
    }
    if command != "notify" {
        return Err(anyhow::anyhow!("unknown command: {command}"));
    }
    let mut provider = None;
    while let Some(argument) = args.next() {
        if argument == "--provider" {
            let value = args.next().context("--provider requires a value")?;
            provider = Some(value.parse::<Provider>().map_err(anyhow::Error::msg)?);
        } else if argument == "--llmeter-hook" {
            // Marker used to identify LLMeter-managed Claude hooks during
            // uninstall. It has no effect on sync behavior.
        } else {
            return Err(anyhow::anyhow!("unknown notify argument: {argument}"));
        }
    }
    Ok(CliCommand::Notify(provider.unwrap_or(Provider::Codex)))
}

fn prepare_data_dir() -> Result<std::path::PathBuf> {
    let data_dir = hooks::data_dir();
    std::fs::create_dir_all(data_dir.join("logs"))?;
    std::fs::create_dir_all(data_dir.join("backups"))?;
    std::fs::create_dir_all(data_dir.join("hooks"))?;
    std::fs::create_dir_all(data_dir.join("state"))?;
    Ok(data_dir)
}
