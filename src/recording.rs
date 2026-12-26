//! Recordings to turn into text: kept in a temporary file for as long as that takes, and read with ffmpeg,
//! so that an engine only ever gets one kind of sound.
//!
//! They come from outside, so ffmpeg may only read that one file, as one of a few plain formats. None of the
//! errors say what is in a recording.

use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use tempfile::{NamedTempFile, TempPath};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::audio::Sound;
use crate::process;

/// What engines that listen are given: 16 kHz, 16-bit, mono.
pub const RATE: u32 = 16_000;
/// The longest recording that is listened to.
pub const MAX_SECONDS: usize = 600;
/// How long ffmpeg may take. It needs well under a second for a few minutes of speech.
const TIME: Duration = Duration::from_secs(30);
/// What browsers, phones and other programs record or save as: WebM, Ogg, MP4, WAV and the like. Not the
/// formats that name other files, such as playlists.
const FORMATS: &str = "matroska,webm,ogg,mov,mp4,wav,w64,mp3,flac,aac,aiff,caf";

#[derive(Debug, thiserror::Error)]
pub enum Unreadable {
    #[error("the recording isn't sound in a format that can be read, such as WAV, WebM, Ogg or MP4")]
    NotSound,
    #[error("the recording is longer than {} minutes", MAX_SECONDS / 60)]
    TooLong,
    /// The recording may be fine.
    #[error("{0}")]
    Failed(String),
}

/// An upload on its way in. The file is only for this user, and goes when this does.
pub struct Upload {
    file: File,
    path: TempPath,
}

impl Upload {
    pub fn new() -> io::Result<Upload> {
        let (file, path) = NamedTempFile::with_prefix("syrinx-")?.into_parts();
        Ok(Upload { file: File::from_std(file), path })
    }

    pub async fn write(&mut self, piece: &[u8]) -> io::Result<()> {
        self.file.write_all(piece).await
    }

    /// Everything has come in.
    pub async fn finish(mut self) -> io::Result<TempPath> {
        self.file.flush().await?;
        Ok(self.path)
    }
}

/// The sound in the file, which is deleted before this returns. If nobody waits for it any more, ffmpeg is
/// stopped and the file deleted all the same.
pub async fn read(ffmpeg: &Path, file: TempPath) -> Result<Sound, Unreadable> {
    let nobody_waits = CancellationToken::new();
    let _guard = nobody_waits.clone().drop_guard();
    let ffmpeg = ffmpeg.to_owned();
    // In a task of its own, because ffmpeg has to be gone before Windows lets the file be deleted.
    let work = tokio::spawn(async move {
        let sound = convert(&ffmpeg, &file, nobody_waits).await;
        if let Err(e) = file.close() {
            tracing::error!("a recording couldn't be deleted from the folder for temporary files: {}", e.kind());
        }
        sound
    });
    work.await.unwrap_or_else(|_| Err(Unreadable::Failed("the recording couldn't be read".into())))
}

fn command(ffmpeg: &Path, file: &Path) -> Command {
    let mut input = std::ffi::OsString::from("file:");
    input.push(file);
    let mut command = Command::new(ffmpeg);
    command.args(["-nostdin", "-hide_banner", "-v", "error", "-threads", "1"]);
    command.args(["-protocol_whitelist", "file,pipe", "-format_whitelist", FORMATS, "-i"]).arg(input);
    // A second more than is allowed, to tell a recording that is too long from one that just fits.
    command.args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-t", &(MAX_SECONDS + 1).to_string()]);
    command.args(["-ac", "1", "-ar", &RATE.to_string(), "-f", "s16le", "pipe:1"]);
    command
}

async fn convert(ffmpeg: &Path, file: &Path, nobody_waits: CancellationToken) -> Result<Sound, Unreadable> {
    let failed = |what: String| {
        tracing::error!("ffmpeg ({}) {what}", ffmpeg.display());
        Unreadable::Failed("the server couldn't convert the recording; its log says why".into())
    };
    let (mut child, _tie) =
        process::spawn(command(ffmpeg, file)).map_err(|e| failed(format!("can't be started: {e}")))?;
    let (mut out, mut problems) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let mut pcm = Vec::new();
    let work = async {
        // What it complains about can quote the file, so it isn't logged; but it has to be taken.
        let mut sink = tokio::io::sink();
        let (read, _) = tokio::join!(out.read_to_end(&mut pcm), tokio::io::copy(&mut problems, &mut sink));
        read?;
        child.wait().await
    };
    let ended = tokio::select! {
        ended = timeout(TIME, work) => ended,
        () = nobody_waits.cancelled() => {
            let _ = child.kill().await;
            return Err(Unreadable::Failed("nobody waits for it".into()));
        }
    };
    match ended {
        Ok(Ok(status)) if status.success() => {}
        Ok(Ok(status)) if is_its_own_fault(status) => return Err(failed(format!("doesn't work: {status}"))),
        Ok(Ok(_)) => return Err(Unreadable::NotSound),
        Ok(Err(e)) => return Err(failed(format!("broke off: {e}"))),
        Err(_) => {
            let _ = child.kill().await;
            return Err(failed(format!("took longer than {} seconds", TIME.as_secs())));
        }
    }
    let samples: Vec<i16> = pcm.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
    if samples.len() > MAX_SECONDS * RATE as usize {
        return Err(Unreadable::TooLong);
    }
    Ok(Sound { rate: RATE, samples })
}

/// Whether it couldn't run at all, or crashed. That says nothing about the recording.
fn is_its_own_fault(status: ExitStatus) -> bool {
    // 126 and 127 are what Linux gives a program that lacks a library.
    status.code().is_none_or(|c| matches!(c, 126 | 127))
}

/// Whether ffmpeg is there and runs.
pub fn works(ffmpeg: &Path) -> bool {
    let mut command = std::process::Command::new(ffmpeg);
    command.arg("-version").stdin(std::process::Stdio::null());
    command.output().is_ok_and(|out| out.status.success())
}
