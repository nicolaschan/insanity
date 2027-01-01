use std::{path::PathBuf, process::ExitCode, str::FromStr};

use anyhow::Context;
use clap::{ArgMatches, CommandFactory, Parser, Subcommand, parser::ValueSource};
use insanity_core::built_info;
use insanity_native_tui_app::{
    audio::service::run_audio_service,
    connection_manager::{ConnectionManager, IpVersion},
    supervisor::{RunOutcome, SHUTDOWN_TIMEOUT, run_with_cancellation, supervise_children},
    update,
};
use insanity_tui_adapter::{TuiServiceConfig, run_tui_service};
use serde::Deserialize;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

// Update this number if there is a breaking change.
// This will cause the insanity directory to be renewed.
const BREAKING_CHANGE_VERSION: &str = "1";

// Use INSANITY_CONFIG_LOCATION.iter().collect::<PathBuf>() to create cross-platform path.
const INSANITY_CONFIG_LOCATION: [&str; 2] = ["insanity", "config.toml"];

const INSANITY_LOG_FILENAME: &str = "insanity.log";

#[derive(Parser, Debug)]
#[clap(version = built_info::PKG_VERSION, author = "Nicolas Chan <nicolas@nicolaschan.com>")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Listen port.
    #[clap(short, long, default_value_t = 0)]
    port: u16,

    /// Disables the terminal user interface.
    #[clap(long)]
    no_tui: bool,

    /// Directory to store insanity data.
    #[clap(long)]
    dir: Option<String>,

    /// Path to config file.
    #[clap(short, long)]
    config_file: Option<String>,

    /// Bridge server.
    #[clap(long)]
    bridge: Vec<String>,

    /// Room name to join.
    #[clap(long)]
    room: Option<String>,

    /// ipv4, ipv6, or dualstack
    #[clap(long, value_enum, default_value_t = IpVersion::Dualstack)]
    ip_version: IpVersion,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Connect to room [default]
    Run,
    /// Update insanity.
    Update {
        #[clap(long, default_value_t = false)]
        dry_run: bool,

        #[clap(long, default_value_t = false)]
        force: bool,
    },
    PrintConfig,
    PrintConfigPath,
    PrintLogPath,
}

#[derive(Debug)]
struct RunOptions {
    port: u16,
    no_tui: bool,
    bridge: Vec<String>,
    room: Option<String>,
    ip_version: IpVersion,
}

// RunOptions that can be specified via config file
// Has to exclude: config file path, dir
#[derive(Deserialize, Debug, Default)]
struct OptionalRunOptions {
    port: Option<u16>,
    no_tui: Option<bool>,
    bridge: Option<Vec<String>>,
    room: Option<Option<String>>,
    ip_version: Option<IpVersion>,
}

/// Merges two configuration options, with priority as follows:
/// 1. Explicitly specified options in primary; 2. Secondary; 3. Default value (stored in primary)
fn merge_values<T>(primary: T, secondary: Option<T>, value_source: Option<ValueSource>) -> T {
    match (value_source, secondary) {
        (_, None) => primary,
        (None | Some(ValueSource::DefaultValue), Some(value)) => value,
        (Some(_), _) => primary,
    }
}

// TODO: Can this be cleaned up using a macro?
fn merge_configs(primary: Cli, secondary: OptionalRunOptions, matches: &ArgMatches) -> RunOptions {
    RunOptions {
        port: merge_values(primary.port, secondary.port, matches.value_source("port")),
        no_tui: merge_values(
            primary.no_tui,
            secondary.no_tui,
            matches.value_source("no_tui"),
        ),
        bridge: merge_values(
            primary.bridge,
            secondary.bridge,
            matches.value_source("bridge"),
        ),
        room: merge_values(primary.room, secondary.room, matches.value_source("room")),
        ip_version: merge_values(
            primary.ip_version,
            secondary.ip_version,
            matches.value_source("ip_version"),
        ),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli_opts = match Cli::try_parse() {
        Ok(opts) => opts,
        Err(message) => {
            print!("{message}");
            return ExitCode::from(message.exit_code() as u8);
        }
    };

    match execute(cli_opts).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            println!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli_opts: Cli) -> anyhow::Result<()> {
    match cli_opts.command {
        None | Some(Commands::Run) => {
            let result = run(cli_opts).await;
            match &result {
                Ok(()) => log::info!("Insanity shutdown normally"),
                Err(error) => log::error!("Insanity shutdown with error: {error:#}"),
            }
            log::logger().flush();
            result
        }
        Some(Commands::Update { dry_run, force }) => update::update(dry_run, force).await,
        Some(Commands::PrintConfig) => {
            print_config_file(cli_opts.config_file);
            Ok(())
        }
        Some(Commands::PrintConfigPath) => {
            let config_file_path = get_config_file_path(cli_opts.config_file.as_ref());
            println!("{}", config_file_path.display());
            Ok(())
        }
        Some(Commands::PrintLogPath) => {
            let log_file_path = get_log_file_path(cli_opts.dir.as_ref());
            println!("{}", log_file_path.display());
            Ok(())
        }
    }
}

fn default_config_file_path() -> Option<PathBuf> {
    dirs::config_local_dir()
        .map(|dir| dir.join(INSANITY_CONFIG_LOCATION.iter().collect::<PathBuf>()))
}

fn get_config_file_path(config_file_path_arg: Option<&String>) -> PathBuf {
    config_file_path_arg
        .map(PathBuf::from)
        .or_else(default_config_file_path)
        .expect("No config directory‽")
}

fn get_insanity_dir(dir_arg: Option<&String>) -> PathBuf {
    match dir_arg {
        Some(dir) => PathBuf::from_str(dir).unwrap(),
        None => dirs::data_local_dir()
            .expect("no data directory‽")
            .join("insanity"),
    }
}

fn get_log_file_path(dir_arg: Option<&String>) -> PathBuf {
    get_insanity_dir(dir_arg).join(INSANITY_LOG_FILENAME)
}

fn print_config_file(config_file_path: Option<String>) {
    let config_file_path = get_config_file_path(config_file_path.as_ref());
    match std::fs::read_to_string(config_file_path) {
        Ok(string) => {
            println!("{}", string);
        }
        Err(e) => {
            println!("Error reading config file: {e}");
        }
    };
}

fn load_run_options(cli: Cli) -> anyhow::Result<RunOptions> {
    let config_file_path = std::path::absolute(get_config_file_path(cli.config_file.as_ref()))?;
    log::debug!("Config file path: {:?}", config_file_path);
    let config_file: OptionalRunOptions = match std::fs::read_to_string(&config_file_path) {
        Ok(string) => toml::from_str(&string)
            .with_context(|| format!("Invalid config file {}", config_file_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && cli.config_file.is_none() => {
            OptionalRunOptions::default()
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("Could not read config file {}", config_file_path.display())
            });
        }
    };

    let opts = merge_configs(cli, config_file, &Cli::command().get_matches());
    if opts.bridge.is_empty() {
        let override_note = default_config_file_path()
            .filter(|default| *default != config_file_path)
            .map(|default| {
                format!(
                    " --config-file overrides the default config at {}.",
                    default.display()
                )
            })
            .unwrap_or_default();
        anyhow::bail!(
            "No Baybridge servers configured. Set bridge in {} or pass --bridge <URL>.{override_note}",
            config_file_path.display()
        );
    }

    Ok(opts)
}

async fn run(unprocessed_opts: Cli) -> anyhow::Result<()> {
    let main_cancellation_token = CancellationToken::new();

    // Configure insanity data directory
    let insanity_dir = get_insanity_dir(unprocessed_opts.dir.as_ref());
    renew_dir(&insanity_dir)?;

    // Setup logging
    let log_path = get_log_file_path(unprocessed_opts.dir.as_ref());
    // If RUST_LOG is present it overrides all
    let rust_log: Option<log::LevelFilter> =
        std::env::var("RUST_LOG").ok().and_then(|s| s.parse().ok());
    let own_crate_level = rust_log.unwrap_or(log::LevelFilter::Debug);
    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "{}[{}][{}] {}",
                chrono::Local::now().format("[%Y-%m-%d %H:%M:%S]"),
                record.level(),
                record.target(),
                message
            ))
        })
        .level(rust_log.unwrap_or(log::LevelFilter::Info))
        .level_for("insanity", own_crate_level)
        .level_for("insanity_core", own_crate_level)
        .level_for("insanity_native_tui_app", own_crate_level)
        .level_for("insanity_tui_adapter", own_crate_level)
        .level_for("rubato_audio_source", own_crate_level)
        .level_for("veq", own_crate_level)
        .level_for("udpp", own_crate_level)
        .level_for("baybridge", own_crate_level)
        .chain(fern::log_file(log_path).context("Could not create Insanity log file")?)
        .apply()
        .context("Could not set up logging")?;

    log::info!(
        "Starting insanity v{} ({}; {}; {} profile)",
        built_info::PKG_VERSION,
        built_info::GIT_VERSION.unwrap_or("unknown git"),
        built_info::TARGET,
        built_info::PROFILE
    );

    let opts = load_run_options(unprocessed_opts)?;

    let display_name = format!(
        "{} [{}]",
        whoami::realname(),
        whoami::fallible::hostname().unwrap_or(String::from("unknown"))
    );

    // Channels shared by the services
    let (backend_tx, backend_rx) = mpsc::unbounded_channel();
    let (audio_ready_tx, audio_ready_rx) = oneshot::channel();

    let mut children: JoinSet<anyhow::Result<()>> = JoinSet::new();

    let app_events = if opts.no_tui {
        None
    } else {
        Some(mpsc::unbounded_channel())
    };
    let app_event_sender = app_events.as_ref().map(|(tx, _rx)| tx.clone());

    let conn_builder = ConnectionManager::builder()
        .base_dir(insanity_dir)
        .listen_port(opts.port)
        .bridge_servers(opts.bridge.clone())
        .ip_version(opts.ip_version)
        .display_name(display_name.clone())
        .cancellation_token(main_cancellation_token.clone())
        .user_action_channel((backend_tx.clone(), backend_rx))
        .audio_ready(audio_ready_rx)
        .maybe_app_event_sender(app_event_sender)
        .maybe_room_name(opts.room.clone())
        .build();

    if let Some((app_event_tx, app_event_rx)) = app_events {
        let tui_config = TuiServiceConfig {
            servers: opts.bridge.clone(),
            room: opts.room.clone(),
            display_name: Some(display_name.clone()),
        };
        children.spawn(run_tui_service(
            main_cancellation_token.clone(),
            tui_config,
            backend_tx,
            (app_event_tx, app_event_rx),
        ));
    }
    children.spawn(run_audio_service(
        main_cancellation_token.clone(),
        audio_ready_tx,
    ));
    children.spawn(conn_builder.run());

    let signal_token = main_cancellation_token.clone();
    children.spawn(async move {
        match run_with_cancellation(
            async {
                tokio::signal::ctrl_c()
                    .await
                    .context("ctrl-c watcher failed")
            },
            signal_token.clone(),
        )
        .await
        {
            RunOutcome::Completed(Ok(())) => {
                signal_token.cancel();
                Ok(())
            }
            RunOutcome::Completed(Err(error)) => Err(error),
            RunOutcome::Cancelled => Ok(()),
        }
    });

    let cause = supervise_children(children, &main_cancellation_token, SHUTDOWN_TIMEOUT).await;

    match cause {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn renew_dir(dir: &PathBuf) -> anyhow::Result<()> {
    let version_file = dir.join("version");
    let version = match std::fs::read_to_string(&version_file) {
        Ok(v) => v,
        Err(_) => String::from("0"),
    };

    if version != BREAKING_CHANGE_VERSION {
        log::info!(
            "Renewing insanity directory: found version {version} but code uses {BREAKING_CHANGE_VERSION}"
        );
        if let Err(e) = std::fs::remove_dir_all(dir) {
            log::debug!("Error on removing directory. Continuing anyway. Error {e}");
        }
    }

    std::fs::create_dir_all(dir)?;
    std::fs::write(&version_file, BREAKING_CHANGE_VERSION)?;
    Ok(())
}
