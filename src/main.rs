use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use jiff::civil::Date;
use syrinx::adapters::Adapter;
use syrinx::config::Config;
use syrinx::keys::{KeyStore, Permission};
use syrinx::logs::{Keep, Logs};
use syrinx::recording;
use syrinx::server::{self, Host};
use syrinx::voices::{self, Imported, Library};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

/// A speech server that runs engines that speak and listen behind one OpenAI-style API
#[derive(Parser)]
#[command(version = syrinx::VERSION)]
struct Cli {
    /// The config file
    #[arg(long, short, global = true, env = "SYRINX_CONFIG", default_value = "syrinx.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server
    Serve,
    /// Read the config file and say whether it's right
    Check,
    /// Make, list and revoke API keys. Changes count at once, also while the server runs
    #[command(subcommand)]
    Key(KeyCommand),
    /// List, import, describe and delete voices. Changes count at once, also while the server runs
    #[command(subcommand)]
    Voice(VoiceCommand),
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Make a key and show it, this one time
    Add {
        /// Who or what it's for
        name: String,
        /// What it may do
        #[arg(long, value_delimiter = ',', default_value = "speak")]
        allow: Vec<Permission>,
    },
    List,
    Revoke {
        /// The key's name or id
        key: String,
    },
}

#[derive(Subcommand)]
enum VoiceCommand {
    List,
    /// Copy the voices from a tts-server --voices-dir folder: <name>.wav with its text in <name>.txt
    Import {
        folder: PathBuf,
        /// Replace voices that are already here
        #[arg(long)]
        replace: bool,
    },
    /// Record whose voice it is, when they agreed, or which model speaks it
    Set {
        name: String,
        #[arg(long)]
        person: Option<String>,
        /// A date like 2026-12-24
        #[arg(long)]
        agreed_on: Option<Date>,
        /// The model to use when a request names none
        #[arg(long)]
        default_model: Option<String>,
    },
    /// Delete a voice and its recordings
    Delete {
        name: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("syrinx: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let config = Config::load(&cli.config)?;
    let path = std::path::absolute(&cli.config)?;
    let base = path.parent().unwrap_or(Path::new("."));
    match cli.command {
        Command::Serve => {
            let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
            // At `trace` it writes down every message of a live session: the sound and the text.
            let filter = filter.add_directive("tungstenite=off".parse()?);
            let written = tracing_subscriber::fmt::layer()
                .with_target(false)
                .with_ansi(std::io::stdout().is_terminal())
                .with_filter(filter);
            // The dashboard also has what the engines print.
            let logs = Arc::new(Logs::default());
            let kept = Keep(logs.clone()).with_filter(EnvFilter::new("info,syrinx=debug"));
            tracing_subscriber::registry().with(written).with(kept).init();
            let host = Host::new(&cli.config, logs)?;
            tokio::runtime::Runtime::new()?.block_on(async {
                let stop = CancellationToken::new();
                tokio::spawn(stop_on_signal(stop.clone()));
                server::serve(host, stop).await
            })?;
        }
        Command::Check => {
            let engines = server::engines(&config, base)?;
            let mut code = ExitCode::SUCCESS;
            for e in &engines {
                let found = e.config.program.is_file();
                println!("{}: {} {}", e.id, e.config.program.display(), if found { "found" } else { "NOT FOUND" });
                if !found {
                    code = ExitCode::FAILURE;
                }
                if e.adapter.can_transcribe() {
                    let (ffmpeg, works) = (e.adapter.ffmpeg(), recording::works(e.adapter.ffmpeg()));
                    println!("{}: {} {}", e.id, ffmpeg.display(), if works { "works" } else { "DOESN'T WORK" });
                    if !works {
                        code = ExitCode::FAILURE;
                    }
                }
            }
            println!("voices: {}", config.server.voices_dir.display());
            println!(
                "keys:   {}{}",
                config.keys_file().display(),
                if config.server.require_keys { "" } else { " (not required)" }
            );
            return Ok(code);
        }
        Command::Key(command) => keys(&KeyStore::open(config.keys_file())?, command)?,
        Command::Voice(command) => return voice(&config, base, command),
    }
    Ok(ExitCode::SUCCESS)
}

fn keys(store: &KeyStore, command: KeyCommand) -> Result<()> {
    match command {
        KeyCommand::Add { name, allow } => {
            let secret = store.add(&name, &allow)?;
            eprintln!("This key is shown only now. Whoever has it can use the server as {name:?}:");
            println!("{secret}");
        }
        KeyCommand::List => {
            let used = store.last_used()?;
            let day = |t: &jiff::Timestamp| t.strftime("%Y-%m-%d %H:%M UTC").to_string();
            for key in store.list()? {
                let may: Vec<_> = key.permissions.iter().map(ToString::to_string).collect();
                let last = used.get(&key.id).map_or("never".into(), day);
                println!(
                    "{}  {:<20} {:<20} made {}, last used {last}",
                    key.id,
                    key.name,
                    may.join(","),
                    day(&key.created)
                );
            }
        }
        KeyCommand::Revoke { key } => println!("revoked {}", store.revoke(&key)?.name),
    }
    Ok(())
}

fn voice(config: &Config, base: &Path, command: VoiceCommand) -> Result<ExitCode> {
    let library = Library::open(&config.server.voices_dir)?;
    let engines = server::engines(config, base)?;
    match command {
        VoiceCommand::List => {
            let (voices, problems) = library.list()?;
            for v in voices {
                let models: Vec<_> =
                    engines.iter().filter(|e| v.unusable_by(&*e.adapter).is_none()).map(|e| e.id.as_str()).collect();
                let seconds: f64 = v.meta.recordings.iter().map(|r| r.seconds).sum();
                let who = v.meta.person.as_deref().unwrap_or("not recorded whose it is");
                let agreed = v.meta.agreed_on.map_or(String::new(), |d| format!(", agreed on {d}"));
                println!("{:<20} {seconds:>5.1} s  models: {}  ({who}{agreed})", v.meta.name, models.join(", "));
            }
            for (name, why) in problems {
                println!("{name:<20} can't be used: {why}");
            }
        }
        VoiceCommand::Import { folder, replace } => {
            let adapters: Vec<(String, &dyn Adapter)> = engines.iter().map(|e| (e.id.clone(), &*e.adapter)).collect();
            let done = voices::import(&library, &folder, &adapters, replace)?;
            if done.is_empty() {
                bail!("there are no .wav files in {}", folder.display());
            }
            let mut code = ExitCode::SUCCESS;
            for (name, what) in done {
                match what {
                    Imported::Added => println!("{name}: imported"),
                    Imported::Replaced => println!("{name}: replaced"),
                    Imported::Kept => println!("{name}: already here, left as it is (--replace replaces it)"),
                    Imported::Skipped(why) => {
                        println!("{name}: NOT IMPORTED: {why}");
                        code = ExitCode::FAILURE;
                    }
                }
            }
            return Ok(code);
        }
        VoiceCommand::Set { name, person, agreed_on, default_model } => {
            let default_model = match default_model {
                Some(m) => match engines.iter().find(|e| e.is_called(&m)) {
                    Some(e) if !e.adapter.can_speak() => bail!("{} listens and doesn't speak", e.id),
                    Some(e) => Some(e.id.clone()),
                    None => bail!("there is no model {m:?} in the config file"),
                },
                None => None,
            };
            let voice = library.update(&name, |meta| {
                meta.person = person.or(meta.person.take());
                meta.agreed_on = agreed_on.or(meta.agreed_on);
                meta.default_model = default_model.or(meta.default_model.take());
            })?;
            println!("changed {}", voice.meta.name);
        }
        VoiceCommand::Delete { name } => {
            if !library.delete(&name)? {
                bail!("there is no voice called {name}");
            }
            println!("deleted {name} and its recordings");
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn stop_on_signal(stop: CancellationToken) {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! { _ = interrupt => {}, _ = terminate.recv() => {} }
        } else {
            let _ = interrupt.await;
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
    tracing::info!("stopping");
    stop.cancel();
}
