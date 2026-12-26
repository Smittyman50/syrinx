//! The voice library: one folder per voice.
//!
//! ```text
//! voices/duke/voice.json            name, default model, whose voice it is and when they agreed
//! voices/duke/recordings/01.wav     the original, as it was sent
//! voices/duke/recordings/01.txt     what is said in it
//! voices/duke/prepared/qwen/...     made from the original for one engine; can always be made again
//! ```
//!
//! Nothing is kept in memory: the folders are read when asked for, so voices imported or changed on
//! the command line are there at once. Folders starting with a dot are changes in progress.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::Adapter;
use crate::audio::{self, Sound};
use crate::fsutil;

const VOICE: &str = "voice.json";
const SOURCE: &str = "source.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub name: String,
    pub created: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Whose voice it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agreed_on: Option<Date>,
    pub recordings: Vec<RecordingMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingMeta {
    /// Without the extension: `<file>.wav` and `<file>.txt`.
    file: String,
    pub seconds: f64,
    sha256: String,
}

/// A voice as it is on disk, without the sound.
#[derive(Debug, Clone)]
pub struct Voice {
    pub meta: Meta,
    pub transcripts: Vec<String>,
    dir: PathBuf,
}

/// One recording, ready to be prepared for an engine.
#[derive(Debug, Clone)]
pub struct Recording {
    pub sound: Sound,
    pub transcript: String,
}

/// A voice's files for one engine, by file name.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// Changes when the recordings, the transcripts or the way they are prepared do.
    pub revision: String,
    pub files: BTreeMap<String, Vec<u8>>,
}

/// A folder that isn't a usable voice, and why.
pub type Problem = (String, String);

#[derive(Debug)]
pub struct NewVoice {
    pub name: String,
    wav: Vec<u8>,
    recording: Recording,
    pub default_model: Option<String>,
    pub person: Option<String>,
    pub agreed_on: Option<Date>,
}

/// The name as kept: lowercase, and safe as a folder name on Linux and Windows.
pub fn check_name(name: &str) -> Result<String> {
    let name = name.trim().to_ascii_lowercase();
    let ok = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !name.ends_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || " .-_".contains(c));
    ensure!(
        ok,
        "a voice's name can have letters, digits, spaces and . - _ (64 at most), and starts with a letter or digit"
    );
    // Windows treats these as devices, with any extension. Refused everywhere, so a library can move.
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let numbered = |p| stem.strip_prefix(p).is_some_and(|n: &str| n.len() == 1 && n != "0" && n.parse::<u8>().is_ok());
    ensure!(
        !matches!(stem, "con" | "prn" | "aux" | "nul") && !numbered("com") && !numbered("lpt"),
        "{name:?} can't be used as a name, because Windows reserves it"
    );
    Ok(name)
}

/// Runs of spaces and line breaks become one space.
pub fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn revision<'a>(recipe: &str, recordings: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut hash = Sha256::new();
    hash.update(recipe.as_bytes());
    for (sha256, transcript) in recordings {
        hash.update([0]);
        hash.update(sha256.as_bytes());
        hash.update([0]);
        hash.update(transcript.as_bytes());
    }
    fsutil::hex(&hash.finalize())
}

/// Why an engine can't use recordings of these lengths and transcripts, if it can't.
fn unusable<'a>(adapter: &dyn Adapter, recordings: impl Iterator<Item = (f64, &'a str)>) -> Option<String> {
    if !adapter.can_speak() {
        return Some("it listens and doesn't speak".into());
    }
    let limits = adapter.limits();
    if !limits.can_clone {
        return Some("it can't make voices from recordings".into());
    }
    let (mut seconds, mut silent) = (0.0, false);
    for (length, transcript) in recordings {
        seconds += length;
        silent |= transcript.is_empty();
    }
    if limits.needs_transcript && silent {
        return Some("it needs the text of what is said in the recording (ref_text)".into());
    }
    // A cut would leave a transcript that no longer matches, so a long recording isn't shortened.
    if seconds > limits.max_reference_seconds + 0.5 {
        return Some(format!(
            "the recording is {seconds:.0} seconds long and it can use at most {:.0}",
            limits.max_reference_seconds
        ));
    }
    None
}

impl Voice {
    pub fn unusable_by(&self, adapter: &dyn Adapter) -> Option<String> {
        let lengths = self.meta.recordings.iter().map(|r| r.seconds);
        unusable(adapter, lengths.zip(self.transcripts.iter().map(String::as_str)))
    }

    pub fn revision(&self, adapter: &dyn Adapter) -> String {
        let hashes = self.meta.recordings.iter().map(|r| r.sha256.as_str());
        revision(adapter.recipe(), hashes.zip(self.transcripts.iter().map(String::as_str)))
    }

    fn read(dir: PathBuf) -> Result<Voice> {
        let meta: Meta = serde_json::from_slice(&fs::read(dir.join(VOICE))?).context("voice.json is damaged")?;
        ensure!(!meta.recordings.is_empty(), "it has no recordings");
        let mut transcripts = Vec::new();
        for r in &meta.recordings {
            // File names come from the file, so they don't get to point anywhere else.
            ensure!(check_name(&r.file).is_ok(), "voice.json is damaged");
            let sound = dir.join("recordings").join(format!("{}.wav", r.file));
            ensure!(sound.is_file(), "the recording {}.wav is missing", r.file);
            transcripts.push(match fs::read_to_string(sound.with_extension("txt")) {
                Ok(text) => tidy(&text),
                Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e).context("its transcript can't be read"),
            });
        }
        Ok(Voice { meta, transcripts, dir })
    }
}

impl NewVoice {
    pub fn new(name: &str, wav: Vec<u8>, transcript: &str) -> Result<NewVoice> {
        let name = check_name(name)?;
        let sound = audio::read_wav(&wav)?;
        ensure!(sound.seconds() >= 1.0, "the recording is shorter than a second");
        ensure!(sound.samples.iter().any(|s| *s != 0), "the recording is silent");
        let recording = Recording { sound, transcript: tidy(transcript) };
        Ok(NewVoice { name, wav, recording, default_model: None, person: None, agreed_on: None })
    }

    pub fn unusable_by(&self, adapter: &dyn Adapter) -> Option<String> {
        unusable(adapter, std::iter::once((self.recording.sound.seconds(), self.recording.transcript.as_str())))
    }

    fn sha256(&self) -> String {
        fsutil::hex(&Sha256::digest(&self.wav))
    }

    pub fn prepare(&self, adapter: &dyn Adapter) -> Result<Prepared> {
        Ok(Prepared {
            revision: revision(
                adapter.recipe(),
                std::iter::once((self.sha256().as_str(), self.recording.transcript.as_str())),
            ),
            files: adapter.prepare(std::slice::from_ref(&self.recording))?,
        })
    }
}

#[derive(Debug)]
pub struct Library {
    root: PathBuf,
}

impl Library {
    pub fn open(root: &Path) -> Result<Library> {
        fsutil::create_private_dir(root).with_context(|| format!("can't create {}", root.display()))?;
        let library = Library { root: root.to_owned() };
        library.finish_interrupted()?;
        Ok(library)
    }

    fn lock(&self) -> Result<fs::File> {
        fsutil::lock(&self.root.join(".lock")).context("can't lock the voices folder")
    }

    /// Tidy up after a crash. `.new-` and `.deleted-` folders are thrown away; an `.old-` one is put
    /// back if the voice that was to replace it never arrived.
    fn finish_interrupted(&self) -> Result<()> {
        let _lock = self.lock()?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else { continue };
            if let Some(old) = name.strip_prefix(".old-")
                && !self.root.join(old).exists()
            {
                fs::rename(entry.path(), self.root.join(old))?;
            } else if [".new-", ".old-", ".deleted-"].iter().any(|p| name.starts_with(p)) {
                fs::remove_dir_all(entry.path())
                    .with_context(|| format!("can't remove what is left of a voice in {}", entry.path().display()))?;
            }
        }
        Ok(())
    }

    /// Every voice by name, and the folders that couldn't be read with the reason.
    pub fn list(&self) -> Result<(Vec<Voice>, Vec<Problem>)> {
        let (mut voices, mut problems) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(&self.root).with_context(|| format!("can't read {}", self.root.display()))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !entry.path().is_dir() {
                continue;
            }
            match self.get(&name) {
                Ok(Some(voice)) if voice.meta.name == name => voices.push(voice),
                Ok(Some(_)) => problems.push((name, "the folder's name and the one in voice.json differ".into())),
                Ok(None) => {} // deleted just now
                Err(e) => problems.push((name, format!("{e:#}"))),
            }
        }
        voices.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
        Ok((voices, problems))
    }

    pub fn get(&self, name: &str) -> Result<Option<Voice>> {
        let Ok(name) = check_name(name) else { return Ok(None) };
        let dir = self.root.join(name);
        match Voice::read(dir.clone()) {
            Err(_) if !dir.exists() => Ok(None),
            other => other.map(Some),
        }
    }

    /// Save a voice. One with the same name is replaced.
    pub fn add(&self, new: &NewVoice) -> Result<()> {
        let _lock = self.lock()?;
        let sha256 = new.sha256();
        let mut meta = Meta {
            name: new.name.clone(),
            created: Timestamp::now(),
            default_model: new.default_model.clone(),
            person: new.person.clone(),
            agreed_on: new.agreed_on,
            recordings: vec![RecordingMeta { file: "01".into(), seconds: new.recording.sound.seconds(), sha256 }],
        };
        // The same recording again keeps what was recorded about it. Another one may be of another
        // person, so who agreed must not carry over.
        if let Ok(Some(old)) = self.get(&new.name)
            && old.meta.recordings.len() == 1
            && old.meta.recordings[0].sha256 == meta.recordings[0].sha256
        {
            meta.created = old.meta.created;
            meta.default_model = meta.default_model.or(old.meta.default_model);
            meta.person = meta.person.or(old.meta.person);
            meta.agreed_on = meta.agreed_on.or(old.meta.agreed_on);
        }

        let staging = self.root.join(format!(".new-{}", fsutil::random_hex(6)));
        let place = || -> Result<()> {
            let recordings = staging.join("recordings");
            fsutil::create_private_dir(&recordings)?;
            fsutil::write_private(&recordings.join("01.wav"), &new.wav)?;
            fsutil::write_private(&recordings.join("01.txt"), new.recording.transcript.as_bytes())?;
            fsutil::write_private(&staging.join(VOICE), &serde_json::to_vec_pretty(&meta)?)?;

            let target = self.root.join(&new.name);
            let old = self.root.join(format!(".old-{}", new.name));
            let replaces = target.exists();
            if replaces {
                fs::rename(&target, &old)?;
            }
            if let Err(e) = fs::rename(&staging, &target) {
                if replaces {
                    fs::rename(&old, &target)?;
                }
                return Err(e.into());
            }
            if replaces {
                fs::remove_dir_all(&old).context("the voice was replaced, but its old recording is still there")?;
            }
            Ok(())
        };
        let done = place();
        if done.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        done.with_context(|| format!("can't save the voice {}", new.name))
    }

    /// Delete a voice and its recordings. False if there is no such voice.
    pub fn delete(&self, name: &str) -> Result<bool> {
        let Ok(name) = check_name(name) else { return Ok(false) };
        let _lock = self.lock()?;
        let dir = self.root.join(&name);
        if !dir.exists() {
            return Ok(false);
        }
        let gone = self.root.join(format!(".deleted-{}", fsutil::random_hex(6)));
        fs::rename(&dir, &gone).with_context(|| format!("can't delete the voice {name}"))?;
        if let Err(e) = fs::remove_dir_all(&gone) {
            // Never say a recording is deleted while it isn't: put it back, so it can be tried again.
            let _ = fs::rename(&gone, &dir);
            return Err(e).with_context(|| format!("can't delete the recordings of {name}"));
        }
        Ok(true)
    }

    /// Change what is recorded about a voice.
    pub fn update(&self, name: &str, change: impl FnOnce(&mut Meta)) -> Result<Voice> {
        let _lock = self.lock()?;
        let Some(mut voice) = self.get(name)? else { bail!("there is no voice called {name}") };
        change(&mut voice.meta);
        fsutil::write_atomic(&voice.dir.join(VOICE), &serde_json::to_vec_pretty(&voice.meta)?)?;
        Ok(voice)
    }

    /// The voice's files for one engine, made from the recordings if they aren't there or are old.
    pub fn prepared(&self, voice: &Voice, engine: &str, adapter: &dyn Adapter) -> Result<Prepared> {
        let revision = voice.revision(adapter);
        let dir = voice.dir.join("prepared").join(engine);
        if let Some(ready) = read_prepared(&dir, &revision) {
            return Ok(ready);
        }
        let mut recordings = Vec::new();
        for (meta, transcript) in voice.meta.recordings.iter().zip(&voice.transcripts) {
            let wav = fs::read(voice.dir.join("recordings").join(format!("{}.wav", meta.file)))?;
            recordings.push(Recording { sound: audio::read_wav(&wav)?, transcript: transcript.clone() });
        }
        let prepared = Prepared { revision, files: adapter.prepare(&recordings)? };

        // Only saved while this very voice is still there, so a deleted one doesn't come back.
        let _lock = self.lock()?;
        if self.get(&voice.meta.name)?.is_some_and(|v| v.revision(adapter) == prepared.revision)
            && let Err(e) = write_prepared(&dir, &prepared)
        {
            tracing::warn!("can't keep the files prepared for {}: {e}", voice.meta.name);
        }
        Ok(prepared)
    }
}

/// `source.json`: what the files next to it were made from. Written last.
#[derive(Serialize, Deserialize)]
struct Source {
    revision: String,
    files: Vec<String>,
}

fn read_prepared(dir: &Path, revision: &str) -> Option<Prepared> {
    let source: Source = serde_json::from_slice(&fs::read(dir.join(SOURCE)).ok()?).ok()?;
    if source.revision != revision {
        return None;
    }
    let mut files = BTreeMap::new();
    for name in source.files {
        check_name(&name).ok()?;
        let data = fs::read(dir.join(&name)).ok()?;
        files.insert(name, data);
    }
    Some(Prepared { revision: source.revision, files })
}

fn write_prepared(dir: &Path, prepared: &Prepared) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fsutil::create_private_dir(dir)?;
    for (name, data) in &prepared.files {
        fsutil::write_private(&dir.join(name), data)?;
    }
    let source = Source { revision: prepared.revision.clone(), files: prepared.files.keys().cloned().collect() };
    fsutil::write_atomic(&dir.join(SOURCE), &serde_json::to_vec_pretty(&source)?)?;
    Ok(())
}

#[derive(Debug, PartialEq)]
pub enum Imported {
    Added,
    Replaced,
    /// Already in the library.
    Kept,
    Skipped(String),
}

/// Copy the voices of a `tts-server --voices-dir` folder into the library: `<name>.wav` with the
/// transcript in `<name>.txt`. The folder itself isn't changed.
pub fn import(
    library: &Library,
    folder: &Path,
    adapters: &[(String, &dyn Adapter)],
    replace: bool,
) -> Result<Vec<(String, Imported)>> {
    let mut files: Vec<PathBuf> = fs::read_dir(folder)
        .with_context(|| format!("can't read {}", folder.display()))?
        .map(|e| Ok(e?.path()))
        .collect::<Result<_>>()?;
    files.sort();
    let is = |path: &Path, ext: &str| path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext));
    let mut out = Vec::new();
    for path in files.iter().filter(|p| p.is_file()) {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        if is(path, "spk") && !path.with_extension("wav").exists() {
            out.push((stem, Imported::Skipped("it only has files prepared for Qwen, not the recording".into())));
        } else if is(path, "wav") {
            let done = import_one(library, path, &stem, adapters, replace);
            out.push((stem, done.unwrap_or_else(|e| Imported::Skipped(format!("{e:#}")))));
        }
    }
    Ok(out)
}

fn import_one(
    library: &Library,
    wav: &Path,
    stem: &str,
    adapters: &[(String, &dyn Adapter)],
    replace: bool,
) -> Result<Imported> {
    let exists = library.root.join(check_name(stem)?).exists();
    if exists && !replace {
        return Ok(Imported::Kept);
    }
    let text = match fs::read_to_string(wav.with_extension("txt")) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("its transcript can't be read"),
    };
    let new = NewVoice::new(stem, fs::read(wav)?, &text)?;
    let speakers: Vec<_> = adapters.iter().filter(|(_, a)| a.can_speak()).collect();
    let reasons: Vec<String> =
        speakers.iter().filter_map(|(id, a)| new.unusable_by(*a).map(|why| format!("{id}: {why}"))).collect();
    ensure!(reasons.len() < speakers.len(), "no model can use it ({})", reasons.join("; "));
    library.add(&new)?;
    Ok(if exists { Imported::Replaced } else { Imported::Added })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::testing::Plain;

    fn wav(seconds: f64, value: i16) -> Vec<u8> {
        Sound { rate: 8_000, samples: vec![value; (seconds * 8_000.0) as usize] }.to_wav()
    }

    fn library() -> (tempfile::TempDir, Library) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(&dir.path().join("voices")).unwrap();
        (dir, library)
    }

    fn names(library: &Library) -> Vec<String> {
        library.list().unwrap().0.into_iter().map(|v| v.meta.name).collect()
    }

    #[test]
    fn names_are_safe_folders() {
        assert_eq!(check_name(" Mary Ann ").unwrap(), "mary ann");
        for bad in
            ["", ".", "..", "../x", "a/b", "a\\b", "a:b", "-a", "é", "a.", "con", "NUL.x", "com1", &"a".repeat(65)]
        {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name("com0").is_ok() && check_name("connor").is_ok() && check_name("lpt12").is_ok());
    }

    #[test]
    fn kept_replaced_and_deleted() {
        let (dir, library) = library();
        let mut new = NewVoice::new("Duke", wav(2.0, 5), " Hello \n there ").unwrap();
        new.person = Some("Duke Example".into());
        library.add(&new).unwrap();

        // Opened again, as after a restart.
        let library = Library::open(&dir.path().join("voices")).unwrap();
        let duke = library.get("DUKE").unwrap().unwrap();
        assert_eq!(duke.transcripts, ["Hello there"]);
        assert_eq!(fs::read(duke.dir.join("recordings/01.wav")).unwrap(), wav(2.0, 5));

        // The same recording again keeps the person; another recording doesn't.
        library.add(&NewVoice::new("duke", wav(2.0, 5), "Hello there!").unwrap()).unwrap();
        let again = library.get("duke").unwrap().unwrap();
        assert_eq!(
            (again.meta.person.as_deref(), again.transcripts[0].as_str()),
            (Some("Duke Example"), "Hello there!")
        );
        library.add(&NewVoice::new("duke", wav(2.0, 6), "Hello").unwrap()).unwrap();
        assert_eq!(library.get("duke").unwrap().unwrap().meta.person, None);

        assert!(library.delete("duke").unwrap());
        assert!(!library.delete("duke").unwrap() && !library.delete("../voices").unwrap());
        let left: Vec<_> = fs::read_dir(&library.root).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [".lock"]);
    }

    #[test]
    fn a_crash_loses_nothing() {
        let (_dir, library) = library();
        library.add(&NewVoice::new("a", wav(2.0, 5), "x").unwrap()).unwrap();
        fs::rename(library.root.join("a"), library.root.join(".old-a")).unwrap();
        fs::create_dir(library.root.join(".new-123")).unwrap();
        let library = Library::open(&library.root).unwrap();
        assert_eq!(names(&library), ["a"]);
        assert!(!library.root.join(".new-123").exists());

        fs::write(library.root.join("a/voice.json"), "{").unwrap();
        let (voices, problems) = library.list().unwrap();
        assert!(voices.is_empty() && problems[0].0 == "a");
        assert!(library.delete("a").unwrap(), "a damaged voice can still be deleted");
    }

    #[test]
    fn prepared_once_until_something_changes() {
        let (_dir, library) = library();
        library.add(&NewVoice::new("a", wav(2.0, 5), "x").unwrap()).unwrap();
        let voice = library.get("a").unwrap().unwrap();
        let first = library.prepared(&voice, "qwen", &Plain).unwrap();
        let file = voice.dir.join("prepared/qwen/plain");
        assert_eq!(fs::read(&file).unwrap(), b"x");
        fs::write(&file, "from disk").unwrap();
        assert_eq!(library.prepared(&voice, "qwen", &Plain).unwrap().files["plain"], b"from disk");

        fs::write(voice.dir.join("recordings/01.txt"), "y").unwrap();
        let voice = library.get("a").unwrap().unwrap();
        let second = library.prepared(&voice, "qwen", &Plain).unwrap();
        assert_eq!(second.files["plain"], b"y");
        assert_ne!(first.revision, second.revision);

        library.delete("a").unwrap();
        assert!(library.prepared(&voice, "qwen", &Plain).is_err());
        assert!(!voice.dir.exists());
    }

    #[test]
    fn imports_a_tts_server_folder() {
        let (dir, library) = library();
        let from = dir.path().join("old");
        fs::create_dir(&from).unwrap();
        let put = |name: &str, data: &[u8]| fs::write(from.join(name), data).unwrap();
        put("Duke.wav", &wav(2.0, 5));
        put("Duke.txt", b"It is\ntime.\n");
        put("mary.wav", &wav(2.0, 5));
        put("long.wav", &wav(40.0, 5));
        put("long.txt", b"x");
        put("broken.wav", b"RIFFxx");
        put("codes.spk", b"x");
        put("notes.md", b"x");

        let run = |replace| import(&library, &from, &[("qwen".into(), &Plain)], replace).unwrap();
        let result: BTreeMap<_, _> = run(false).into_iter().collect();
        assert_eq!(result["Duke"], Imported::Added);
        for (name, why) in [
            ("mary", "text of what is said"),
            ("long", "at most 30"),
            ("broken", "WAV"),
            ("codes", "not the recording"),
        ] {
            assert!(matches!(&result[name], Imported::Skipped(w) if w.contains(why)), "{:?}", result[name]);
        }
        assert_eq!(result.len(), 5);
        assert_eq!(names(&library), ["duke"]);
        assert_eq!(library.get("duke").unwrap().unwrap().transcripts, ["It is time."]);

        assert!(run(false).contains(&("Duke".into(), Imported::Kept)));
        assert!(run(true).contains(&("Duke".into(), Imported::Replaced)));
        assert!(from.join("Duke.wav").exists());
    }
}
