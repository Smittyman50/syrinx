//! Changing the config file from the dashboard. An `admin` key is enough to change how the models run,
//! and to add one, but not to decide what programs this machine runs, who may use the server or where it
//! keeps its files: those are changed in the file itself, by somebody who is on the machine.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::config::Config;
use crate::fsutil::{hex, random_hex, write_atomic};
use crate::server;

const SERVER: [&str; 5] =
    ["default_engine", "max_text_chars", "max_upload_mb", "live_idle_seconds", "live_max_minutes"];
const ENGINE: [&str; 14] = [
    "device",
    "gpu_device",
    "slots",
    "threads",
    "keep_loaded",
    "idle_stop_seconds",
    "memory_gb",
    "warm_up",
    "aliases",
    "queue_limit",
    "start_timeout_seconds",
    "stall_timeout_seconds",
    "language",
    "max_reference_seconds",
];
/// Files the engine reads. They can be exchanged for others from the folders that are in use.
const FILES: [&str; 3] = ["model", "codec", "speaker_encoder"];
/// How deep the folders with models are searched, and for how many files.
const DEEP: usize = 3;
const MANY: usize = 300;

/// The config file, and what relative paths in it start from.
pub struct ConfigFile {
    pub path: PathBuf,
    pub base: PathBuf,
}

/// What an [`admin`](crate::keys::Permission::Admin) gets to see of it.
#[derive(Debug, Serialize)]
pub struct Shown {
    pub path: PathBuf,
    pub text: String,
    pub revision: String,
    /// Why it can't be saved, if so.
    pub locked: Option<String>,
    /// Model files in the folders that the models in it come from.
    pub files: Vec<PathBuf>,
}

pub fn revision(text: &str) -> String {
    hex(&Sha256::digest(text)[..8])
}

impl ConfigFile {
    pub fn new(path: &Path) -> Result<ConfigFile> {
        let path = std::path::absolute(path)?;
        let base = path.parent().unwrap_or(Path::new(".")).to_owned();
        Ok(ConfigFile { path, base })
    }

    pub fn read(&self) -> Result<String> {
        fs::read_to_string(&self.path).with_context(|| format!("can't read the config file {}", self.path.display()))
    }

    pub fn show(&self) -> Result<Shown> {
        let text = self.read()?;
        let folders = toml::from_str(&text).map(|t| self.folders(&t)).unwrap_or_default();
        let mut files = BTreeSet::new();
        for folder in &folders {
            search(folder, DEEP, &mut files);
        }
        Ok(Shown {
            path: self.path.clone(),
            revision: revision(&text),
            text,
            locked: self.try_writing().err().map(|e| format!("Syrinx may not change this file: {e}")),
            files: files.into_iter().collect(),
        })
    }

    /// Everything a start would find wrong with this text.
    pub fn check(&self, text: &str) -> Result<Config> {
        let config = Config::parse(text, &self.base)?;
        for engine in server::engines(&config, &self.base)? {
            let program = &engine.config.program;
            ensure!(program.is_file(), "[engines.{}] there is no program {}", engine.id, program.display());
        }
        Ok(config)
    }

    /// Whether this text may take the place of `old`, when it comes from the dashboard.
    pub fn check_change(&self, old: &str, text: &str) -> Result<()> {
        Config::parse(text, &self.base)?;
        let new: Table = toml::from_str(text)?;
        let old: Table =
            toml::from_str(old).context("the file on the server has a mistake, which has to be repaired there")?;
        let nothing = Table::new();
        let section = |t: &Table, name: &str| t.get(name).and_then(Value::as_table).cloned().unwrap_or_default();
        let (was, is) = (section(&old, "server"), section(&new, "server"));
        if let Some(key) = changed(&was, &is).into_iter().find(|k| !SERVER.contains(k) && *k != "listen") {
            bail!("[server] {key} can only be changed in the file on the server itself");
        }
        // Another port is fine. Another address could open the server to a network it was kept from.
        let address = |t: &Table| t.get("listen")?.as_str()?.parse::<SocketAddr>().ok();
        let (from, to) = (address(&was), address(&is));
        ensure!(
            from.map(|a| a.ip()) == to.map(|a| a.ip()),
            "[server] only the port in listen can be changed here; the address can only be changed in the file on the \
             server itself"
        );
        if let Some(to) = to.filter(|_| from != to) {
            TcpListener::bind(to).with_context(|| format!("[server] listen: the port {} can't be used", to.port()))?;
        }
        let folders = self.folders(&old);
        let (was, is) = (section(&old, "engines"), section(&new, "engines"));
        for (id, engine) in &is {
            let engine = engine.as_table().unwrap_or(&nothing);
            let own = was.get(id).and_then(Value::as_table);
            // A new one, or one with a new name, has to be started just like one that is there.
            let like = own.or_else(|| {
                was.values().filter_map(Value::as_table).find(|other| {
                    let differs = changed(other, engine);
                    differs.iter().all(|k| ENGINE.contains(k) || FILES.contains(k))
                })
            });
            let Some(like) = like else {
                bail!(
                    "[engines.{id}] a new model has to use the adapter, the program and the extra settings of one \
                     that is in the file already; others can only be added on the server itself"
                );
            };
            for key in changed(like, engine) {
                let value = engine.get(key);
                if FILES.contains(&key) {
                    if let Some(value) = value {
                        let file = self.base.join(value.as_str().unwrap_or_default());
                        self.check_file(&file, &folders).with_context(|| format!("[engines.{id}] {key}"))?;
                    }
                } else if !ENGINE.contains(&key) {
                    bail!("[engines.{id}] {key} can only be changed in the file on the server itself");
                } else if value.and_then(Value::as_str).is_some_and(|v| v.starts_with('-')) {
                    // It's handed to the engine's program, which would take it for a flag.
                    bail!("[engines.{id}] {key} can't start with a -");
                }
            }
        }
        // Last, because it says which files there are.
        self.check(text).map(|_| ())
    }

    /// Save it, unless the file is another one by now. The one before is kept beside it.
    pub fn save(&self, text: &str, revision: &str) -> Result<Saved> {
        let old = self.read()?;
        if self::revision(&old) != revision {
            return Ok(Saved::Outdated);
        }
        if let Err(e) = self.check_change(&old, text) {
            return Ok(Saved::Wrong(format!("{e:#}")));
        }
        self.write(&self.path.with_extension("prev.toml"), &old)?;
        self.write(&self.path, text)?;
        Ok(Saved::Done)
    }

    fn write(&self, path: &Path, text: &str) -> Result<()> {
        let may = fs::metadata(&self.path)?.permissions();
        write_atomic(path, text.as_bytes()).with_context(|| format!("can't write {}", path.display()))?;
        fs::set_permissions(path, may)?;
        Ok(())
    }

    fn try_writing(&self) -> io::Result<()> {
        let probe = self.base.join(format!(".syrinx-{}.tmp", random_hex(4)));
        fs::OpenOptions::new().write(true).create_new(true).open(&probe)?;
        fs::remove_file(&probe)
    }

    /// The folders that hold the files of the models in a config.
    fn folders(&self, config: &Table) -> BTreeSet<PathBuf> {
        let engines = config.get("engines").and_then(Value::as_table);
        let files = engines.into_iter().flat_map(|e| e.values()).flat_map(|engine| {
            FILES.iter().filter_map(|key| Some(self.base.join(engine.get(*key)?.as_str()?))).collect::<Vec<_>>()
        });
        files.filter_map(|f| Some(fs::canonicalize(f).ok()?.parent()?.to_owned())).collect()
    }

    fn check_file(&self, file: &Path, folders: &BTreeSet<PathBuf>) -> Result<()> {
        // Through links, so that one can't lead out of the folder. It doesn't tell what there is elsewhere.
        let real = fs::canonicalize(file).ok().filter(|f| f.is_file());
        ensure!(
            real.is_some_and(|real| folders.iter().any(|f| real.starts_with(f))),
            "{} isn't a file in a folder that a model in the file on the server comes from",
            file.display()
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    Done,
    /// Somebody changed the file in the meantime.
    Outdated,
    Wrong(String),
}

/// The settings that aren't the same in both.
fn changed<'a>(a: &'a Table, b: &'a Table) -> BTreeSet<&'a str> {
    a.keys().chain(b.keys()).map(String::as_str).filter(|k| a.get(*k) != b.get(*k)).collect()
}

fn search(folder: &Path, deep: usize, found: &mut BTreeSet<PathBuf>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else { continue };
        if found.len() >= MANY {
            return;
        }
        if kind.is_dir() && deep > 1 {
            search(&path, deep - 1, found);
        } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) && path.is_file() {
            found.insert(plain(path));
        }
    }
}

/// Windows writes the paths it has looked up as `\\?\C:\...`.
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(short) if !short.starts_with("UNC") => short.into(),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# How we run it
[server]
listen = '127.0.0.1:8880'
voices_dir = 'voices'
default_engine = 'qwen'

[engines.qwen]
adapter = 'qwentts'
program = 'bin/tts-server'
model = 'models/a.gguf'
codec = 'models/codec.gguf'
device = 'cpu' # no GPU yet
";

    fn bench() -> (tempfile::TempDir, ConfigFile) {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["bin", "models/more", "elsewhere"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let files = [
            "bin/tts-server",
            "bin/sh",
            "models/a.gguf",
            "models/codec.gguf",
            "models/more/b.gguf",
            "elsewhere/c.gguf",
        ];
        for file in files {
            fs::write(dir.path().join(file), "").unwrap();
        }
        fs::write(dir.path().join("syrinx.toml"), TEXT).unwrap();
        let file = ConfigFile::new(&dir.path().join("syrinx.toml")).unwrap();
        (dir, file)
    }

    #[test]
    fn how_models_run_can_be_changed() {
        let (dir, file) = bench();
        let more = "slots = 2\nmemory_gb = 7.5\naliases = ['tts-1']\nlanguage = 'English'\ngpu_device = 'CUDA1'\n";
        let new = TEXT.replace("'cpu'", "'gpu'").replace("models/a", "models/more/b") + more;
        let shown = file.show().unwrap();
        assert_eq!((shown.files.len(), &shown.locked), (3, &None));
        assert_eq!(file.save(&new, &shown.revision).unwrap(), Saved::Done);
        assert_eq!(file.read().unwrap(), new);
        assert_eq!(fs::read_to_string(dir.path().join("syrinx.prev.toml")).unwrap(), TEXT);
        // It's another file now, so what was made from the old one doesn't replace it.
        assert_eq!(file.save(TEXT, &shown.revision).unwrap(), Saved::Outdated);
    }

    #[test]
    fn models_can_be_added_renamed_and_removed() {
        let (_dir, file) = bench();
        let second = "[engines.two]\nadapter = 'qwentts'\nprogram = 'bin/tts-server'\nmodel = 'models/more/b.gguf'\n\
                      codec = 'models/codec.gguf'\nidle_stop_seconds = 60\n";
        file.check_change(TEXT, &format!("{TEXT}{second}")).unwrap();
        file.check_change(&format!("{TEXT}{second}"), TEXT).unwrap();
        file.check_change(TEXT, &TEXT.replace("'qwen'", "'q'").replace("engines.qwen", "engines.q")).unwrap();
    }

    #[test]
    fn what_runs_and_who_may_use_it_is_decided_on_the_server() {
        let (_dir, file) = bench();
        let refused = |new: String| format!("{:#}", file.check_change(TEXT, &new).unwrap_err());
        let on_the_server = "on the server itself";
        for (from, to) in [
            ("bin/tts-server", "bin/sh"),
            ("127.0.0.1", "0.0.0.0"),
            ("'voices'", "'elsewhere'"),
            ("[server]", "[server]\nrequire_keys = false"),
            ("[server]", "[server]\nkeys_file = 'elsewhere/keys.json'"),
            ("device =", "extra_args = ['--log-file', '/etc/passwd']\ndevice ="),
        ] {
            assert!(refused(TEXT.replace(from, to)).contains(on_the_server), "{to}");
        }
        let new = "[engines.x]\nadapter = 'qwentts'\nmodel = 'models/a.gguf'\ncodec = 'models/codec.gguf'\n";
        for more in ["program = 'bin/sh'", "program = 'bin/tts-server'\nextra_args = ['-x']"] {
            assert!(refused(format!("{TEXT}{new}{more}\n")).contains(on_the_server), "{more}");
        }
        // Another name doesn't make it another model.
        let renamed = TEXT.replace("'qwen'", "'q'").replace("engines.qwen", "engines.q");
        assert!(refused(renamed.replace("bin/tts-server", "bin/sh")).contains(on_the_server));

        for model in ["elsewhere/c.gguf", "models/../elsewhere/c.gguf"] {
            assert!(refused(TEXT.replace("models/a.gguf", model)).contains("isn't a file in"), "{model}");
        }
        // The port may be another one, if it's free.
        file.check_change(TEXT, &TEXT.replace(":8880", ":0")).unwrap();
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = taken.local_addr().map(|a| (a.port(), taken)).unwrap();
        assert!(refused(TEXT.replace("8880", &taken.0.to_string())).contains("can't be used"));

        assert!(refused(TEXT.replace("models/a.gguf", "models/none.gguf")).contains("isn't a file in"));
        assert!(refused(TEXT.replace("models/a.gguf", "models/more")).contains("isn't a file in"));
        assert!(refused(format!("{TEXT}language = '--host=0.0.0.0'\n")).contains("can't start with"));
        assert!(refused(TEXT.replace("device", "devise")).contains("devise"));
        assert!(refused(TEXT.replace("'cpu'", "'cpu")).contains("line 12"));
    }

    #[cfg(unix)]
    #[test]
    fn links_dont_lead_out_of_the_folder() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, file) = bench();
        symlink(dir.path().join("elsewhere/c.gguf"), dir.path().join("models/link.gguf")).unwrap();
        let new = TEXT.replace("models/a.gguf", "models/link.gguf");
        assert!(format!("{:#}", file.check_change(TEXT, &new).unwrap_err()).contains("isn't a file in"));
        // Who may read the file stays the same.
        fs::set_permissions(&file.path, fs::Permissions::from_mode(0o640)).unwrap();
        file.save(&format!("{TEXT}slots = 2\n"), &revision(TEXT)).unwrap();
        assert_eq!(fs::metadata(&file.path).unwrap().permissions().mode() & 0o777, 0o640);
        // In a folder it may not write to, as /etc is for the service, it can only be looked at.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let (locked, saved) = (file.show().unwrap().locked, file.save(TEXT, &revision(&file.read().unwrap())));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(locked.unwrap().contains("may not change") && saved.is_err());
    }
}
