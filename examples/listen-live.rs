//! Sends WAV files to a live session as fast as somebody would speak them, and prints the text as it comes in,
//! with the seconds since the first sound. Each file is an item of its own.
//!
//!   SYRINX_KEY=syr_... cargo run --example listen-live -- ws://localhost:8880 question.wav
//!
//! The WAV files are 16-bit, 24 kHz or 16 kHz. `ffmpeg -i in.mp3 -ac 1 -ar 24000 -c:a pcm_s16le out.wav` makes one.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use syrinx::audio::{self, Sound};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[derive(Parser)]
struct Args {
    /// The server, such as ws://localhost:8880
    server: String,
    #[arg(required = true)]
    files: Vec<std::path::PathBuf>,
    /// The model to use; without it, the server chooses
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    language: Option<String>,
    /// How much sound each event has
    #[arg(long, default_value_t = 100)]
    piece_ms: usize,
    /// Print each event on a line of its own, as it came, with `at` for the seconds since the first sound
    #[arg(long)]
    json: bool,
    #[arg(env = "SYRINX_KEY", long, hide_env_values = true)]
    key: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let mut sounds = Vec::new();
    for file in &args.files {
        let data = std::fs::read(file).with_context(|| format!("can't read {}", file.display()))?;
        sounds.push(audio::read_wav(&data).with_context(|| format!("{} can't be used", file.display()))?);
    }
    let rate = sounds[0].rate;
    ensure!([24_000, 16_000].contains(&rate), "the sound has to be 24 kHz or 16 kHz");
    ensure!(sounds.iter().all(|s| s.rate == rate), "the files have different rates");

    let mut request = format!("{}/v1/realtime?intent=transcription", args.server).into_client_request()?;
    // As a web page has to do it. Any other client can send "Authorization: Bearer" instead.
    let offer = format!("realtime, openai-insecure-api-key.{}", args.key);
    request.headers_mut().insert("sec-websocket-protocol", offer.parse()?);
    let (socket, _) = connect_async(request).await?;
    let (mut to, mut from) = socket.split();
    let settings = json!({"type": "session.update", "session": {"type": "transcription", "audio": {"input": {
        "format": {"type": "audio/pcm", "rate": rate},
        "transcription": {"model": args.model, "language": args.language},
        "turn_detection": null,
    }}}});
    to.send(Message::text(settings.to_string())).await?;
    while let event = next(&mut from).await?
        && event["type"] != "session.updated"
    {}

    let begun = Instant::now();
    let items = sounds.len();
    let piece = (rate as usize * args.piece_ms / 1000).max(1);
    let talking = tokio::spawn(async move {
        let mut said = 0;
        for Sound { samples, .. } in &sounds {
            for samples in samples.chunks(piece) {
                // A microphone has a piece when the last of it was spoken.
                said += samples.len();
                let at = Duration::from_secs_f64(said as f64 / f64::from(rate));
                tokio::time::sleep_until((begun + at).into()).await;
                let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                let event = json!({"type": "input_audio_buffer.append", "audio": STANDARD.encode(pcm)});
                to.send(Message::text(event.to_string())).await?;
            }
            to.send(Message::text(json!({"type": "input_audio_buffer.commit"}).to_string())).await?;
        }
        anyhow::Ok(to)
    });

    let (mut done, mut text) = (0, String::new());
    while done < items {
        let mut event = next(&mut from).await?;
        let at = begun.elapsed().as_secs_f64();
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        if kind.ends_with(".delta") {
            text += event["delta"].as_str().unwrap_or_default();
        } else if kind.ends_with(".completed") {
            ensure!(event["transcript"] == text, "the pieces aren't the transcript");
            text.clear();
            done += 1;
        }
        if args.json {
            event["at"] = at.into();
            println!("{event}");
        } else if let Some(delta) = event["delta"].as_str() {
            println!("{at:8.2}  {delta}");
        } else if let Some(all) = event["transcript"].as_str() {
            println!("{at:8.2}  = {all}");
        }
        std::io::stdout().flush()?;
    }
    talking.await??.close().await?;
    Ok(())
}

async fn next(
    from: &mut (impl StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin),
) -> Result<Value> {
    loop {
        match from.next().await.context("the server hung up")?? {
            Message::Text(text) => {
                let event: Value = serde_json::from_str(&text)?;
                if event["type"] == "error" {
                    bail!("{}", event["error"]["message"].as_str().unwrap_or("the server sent an error"));
                }
                return Ok(event);
            }
            Message::Close(_) => bail!("the server hung up"),
            _ => {}
        }
    }
}
