//! The config file. Unknown settings are errors, so a typo is noticed at start.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    #[serde(default)]
    pub engines: BTreeMap<String, EngineConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    pub voices_dir: PathBuf,
    pub default_engine: String,
    /// Where key hashes are kept. Next to the voices folder when left out, never inside it: a
    /// backup of the voices shouldn't carry the keys.
    pub keys_file: Option<PathBuf>,
    #[serde(default = "yes")]
    pub require_keys: bool,
    /// The largest request that brings a recording: one to turn into text, or for a voice, where base64 makes
    /// it a third larger.
    #[serde(default = "default_upload")]
    pub max_upload_mb: usize,
    #[serde(default = "default_text")]
    pub max_text_chars: usize,
    /// A live session that sends nothing for this long is closed. Silence is something: it is sound.
    #[serde(default = "default_live_idle")]
    pub live_idle_seconds: u64,
    /// How long one live session can be open.
    #[serde(default = "default_live_max")]
    pub live_max_minutes: u64,
}

/// What every engine has. Whatever else is in its section belongs to its adapter.
#[derive(Debug, Clone, Deserialize)]
pub struct EngineConfig {
    pub adapter: String,
    pub program: PathBuf,
    #[serde(default)]
    pub device: Device,
    #[serde(default = "one")]
    pub slots: usize,
    /// Whether it is loaded all the time, or only when somebody wants it. See [`on_demand`](Self::on_demand).
    pub keep_loaded: Option<bool>,
    /// How long an engine that is loaded on demand may do nothing before it is stopped.
    pub idle_stop_seconds: Option<u64>,
    /// How much memory it takes. One that is loaded on demand then isn't started without that much.
    pub memory_gb: Option<f64>,
    /// Speak a word in each voice after a start. The first speech of an engine is slow.
    #[serde(default = "yes")]
    pub warm_up: bool,
    /// Other names clients may use for this model.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Requests that may wait for a slot before new ones are told to come back later.
    #[serde(default = "default_queue")]
    pub queue_limit: usize,
    #[serde(default = "default_start")]
    pub start_timeout_seconds: u64,
    /// An engine that makes no sound for this long, or needs longer than this for a recording or a piece of
    /// live sound, is taken to be stuck, and is restarted.
    #[serde(default = "default_stall")]
    pub stall_timeout_seconds: u64,
    #[serde(flatten)]
    pub options: toml::Table,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    Cpu,
    Gpu,
    #[default]
    Auto,
}

fn yes() -> bool {
    true
}
fn one() -> usize {
    1
}
fn default_upload() -> usize {
    40
}
fn default_text() -> usize {
    10_000
}
fn default_live_idle() -> u64 {
    60
}
fn default_live_max() -> u64 {
    60
}
fn default_queue() -> usize {
    32
}
fn default_start() -> u64 {
    300
}
fn default_stall() -> u64 {
    120
}

impl EngineConfig {
    pub fn on_demand(&self) -> bool {
        !self.keep_loaded.unwrap_or(self.idle_stop_seconds.is_none())
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("can't read the config file {}", path.display()))?;
        let base = std::path::absolute(path)?;
        Config::parse(&text, base.parent().unwrap_or(Path::new(".")))
            .with_context(|| format!("in the config file {}", path.display()))
    }

    /// `base` is what relative paths in the file start from.
    pub fn parse(text: &str, base: &Path) -> Result<Config> {
        let mut config: Config = toml::from_str(text)?;
        let server = &mut config.server;
        server.voices_dir = base.join(&server.voices_dir);
        let beside = server.voices_dir.with_file_name("keys.json");
        server.keys_file = Some(server.keys_file.as_ref().map_or(beside, |k| base.join(k)));
        for engine in config.engines.values_mut() {
            engine.program = base.join(&engine.program);
        }
        config.check()?;
        Ok(config)
    }

    pub fn keys_file(&self) -> &Path {
        self.server.keys_file.as_deref().expect("set by parse")
    }

    /// Next to the voices folder too. Syrinx can write there, as it makes that folder.
    pub fn stats_file(&self) -> PathBuf {
        self.server.voices_dir.with_file_name("stats.json")
    }

    fn check(&self) -> Result<()> {
        ensure!(
            self.engines.contains_key(&self.server.default_engine),
            "default_engine is {:?}, but there is no [engines.{}] section",
            self.server.default_engine,
            self.server.default_engine
        );
        let a_day = "which is a day";
        ensure!((1..=86_400).contains(&self.server.live_idle_seconds), "live_idle_seconds can be 1 to 86400, {a_day}");
        ensure!((1..=1440).contains(&self.server.live_max_minutes), "live_max_minutes can be 1 to 1440, {a_day}");
        let mut names: BTreeMap<String, &str> = BTreeMap::new();
        for (id, engine) in &self.engines {
            // The id is also a folder name inside each voice.
            ensure!(
                crate::voices::check_name(id).is_ok_and(|n| &n == id),
                "engine name {id:?}: use lowercase letters, digits and . - _"
            );
            ensure!(engine.slots >= 1, "[engines.{id}] slots must be at least 1");
            ensure!(
                engine.on_demand() || engine.idle_stop_seconds.is_none(),
                "[engines.{id}] has both keep_loaded = true and idle_stop_seconds; leave one out"
            );
            ensure!(engine.idle_stop_seconds != Some(0), "[engines.{id}] idle_stop_seconds must be at least 1");
            ensure!(
                engine.memory_gb.is_none_or(|m| m > 0.0 && m.is_finite()),
                "[engines.{id}] memory_gb must be more than 0"
            );
            for name in engine.aliases.iter().chain([id]) {
                if let Some(other) = names.insert(name.to_lowercase(), id) {
                    bail!("the model name {name:?} is used by both {other} and {id}");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SKETCH: &str = r#"
        [server]
        listen = "0.0.0.0:8880"
        voices_dir = "data/voices"
        default_engine = "qwen"
        [engines.qwen]
        adapter = "qwentts"
        program = "tts-server"
        model = "a.gguf"
        device = "cpu"
    "#;

    #[test]
    fn defaults_are_safe() {
        let c = Config::parse(SKETCH, Path::new("/etc/syrinx")).unwrap();
        assert!(c.server.require_keys);
        assert_eq!(c.server.voices_dir, Path::new("/etc/syrinx").join("data/voices"));
        assert_eq!(c.keys_file(), Path::new("/etc/syrinx").join("data/keys.json"));
        assert!(!c.engines["qwen"].on_demand());
        for more in ["keep_loaded = false", "idle_stop_seconds = 9"] {
            let c = Config::parse(&format!("{SKETCH}\n{more}"), Path::new("/")).unwrap();
            assert!(c.engines["qwen"].on_demand(), "{more}");
        }
        assert_eq!(c.engines["qwen"].options["model"].as_str(), Some("a.gguf"));
    }

    #[test]
    fn mistakes_are_named() {
        let fails = |from: &str, to: &str| {
            let text = SKETCH.replace(from, to);
            assert_ne!(text, SKETCH);
            Config::parse(&text, Path::new("/")).unwrap_err().to_string()
        };
        assert!(fails("[server]", "[server]\nlive_idle_seconds = 0").contains("live_idle_seconds"));
        assert!(fails("[server]", "[server]\nlive_max_minutes = 0").contains("live_max_minutes"));
        assert!(fails("default_engine = \"qwen\"", "default_engine = \"zonos\"").contains("zonos"));
        assert!(fails("voices_dir", "voice_dir").contains("voice_dir"));
        assert!(fails("device = \"cpu\"", "keep_loaded = true\nidle_stop_seconds = 9").contains("leave one out"));
        assert!(fails("device = \"cpu\"", "slots = 0").contains("slots"));
        assert!(fails("device = \"cpu\"", "aliases = [\"Qwen\"]").contains("used by both"));
    }
}
