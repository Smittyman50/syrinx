# Syrinx

A self-hosted speech server. It runs engines that speak, and ones that turn speech into text, behind one OpenAI-style API, with API keys and a library of voices made from recordings.

The server is written in Rust and is the only part on the network. Each engine is a program of its own that listens on this machine only. Syrinx starts it, watches it, starts it again when it stops, and lets requests wait their turn.

![Clients and the dashboard reach Syrinx on your server. It checks the API key, reads the voice from the voice library, and passes the work to tts-server, zonos3-server or parakeet-server, which only listen on that machine.](docs/diagrams/overview.svg)

It works with two engines that speak:

| Adapter | Engine | Needs for a voice |
|---|---|---|
| `qwentts` | [qwentts.cpp](https://github.com/ServeurpersoCom/qwentts.cpp)'s `tts-server` with a Qwen3-TTS Base model | up to 30 seconds and what is said in it |
| `zonos3` | [ZONOS3-Mini](https://github.com/Zyphra/ZONOS3-Mini/tree/main/servers/ggml)'s `zonos3-server`, and ffmpeg | up to 60 seconds |

and two that listen:

| Adapter | Engine | Needs |
|---|---|---|
| `parakeet` | [parakeet.cpp](https://github.com/mudler/parakeet.cpp)'s `parakeet-server` with NVIDIA's [Parakeet TDT 0.6B v2](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2), which knows English only | ffmpeg |
| `parakeet-live` | `parakeet-live`, a small program [in this repository](engines/parakeet-live) around parakeet.cpp, with NVIDIA's [Nemotron 3.5 ASR Streaming 0.6B](https://huggingface.co/nvidia/nemotron-3.5-asr-streaming-0.6b): text while somebody is still speaking | to be [built](#build-parakeet-live) |

A model is either kept loaded or loaded on demand. One that is kept loaded says a word in each voice when it starts, so that the first reply isn't slow. One that is loaded on demand is started by the first request, stops after ten minutes without one, and makes room when another needs its memory.

## How a request goes through it

**Speaking.** Syrinx checks the key and looks up the voice, which also says which models can use it. Then the request waits for its turn with the engine. Each piece of sound goes to the client as soon as it's made, so playback starts long before the last word is ready. (With `response_format` set to `wav`, the client gets one file at the end.)

![The client sends text, a voice and its key. Syrinx refuses a bad key, looks up the voice, waits for a turn, sends the text to the engine, and passes on each piece of sound at once.](docs/diagrams/speaking.svg)

**Listening.** The recording goes into a temporary file that only Syrinx can read. When it's the request's turn, ffmpeg turns it into the one format that Parakeet takes, and the file is deleted straight away, also when something goes wrong or the client hangs up. A long recording is cut at pauses into pieces of 30 seconds at most, and the client gets the whole text at once.

![The client sends a recording and its key. Syrinx saves the recording in a temporary file, has ffmpeg convert it, deletes the file, sends the sound to parakeet-server in pieces, and answers with the whole text.](docs/diagrams/listening.svg)

**Listening live.** The sound comes in over a WebSocket while it's being recorded, and goes to the engine a piece at a time. The engine sends back words as soon as it's sure of them, and Syrinx passes them on at once. A session keeps its turn while it's open.

A request that can't be done ends at a red arrow. [API](#api) has all the statuses.

## Set it up

You need the `syrinx` program and at least one engine with its models. For `tts-server` those are a **base** talker and the tokenizer; for `zonos3-server`, `backbone-ptq.gguf`, `zac-keep2.gguf` and `spk-encoder.gguf`; for `parakeet-server`, `tdt-0.6b-v2-q8_0.gguf`; for `parakeet-live`, `nemotron-3.5-asr-streaming-0.6b-q8_0.gguf`. Both of those are in [mudler/parakeet-cpp-gguf](https://huggingface.co/mudler/parakeet-cpp-gguf). `default_engine` has to be one that speaks. Syrinx doesn't download engines or models.

1. Copy [syrinx.example.toml](syrinx.example.toml) to `syrinx.toml` and put your paths in it. `syrinx check` says whether it's right.
2. Make a key. It's shown only this once.

   ```
   syrinx key add "Agent HQ" --allow speak,manage-voices
   ```
3. Start it with `syrinx serve`. On Linux, [deploy/syrinx.service](deploy/syrinx.service) runs it as a service.

Every command takes `--config <file>`, or reads it from `SYRINX_CONFIG`; without either it's `syrinx.toml` in the current folder. Run the commands as the user the server runs as, so that it can read the files they make:

```
sudo -u syrinx syrinx --config /etc/syrinx/syrinx.toml key list
```

Syrinx speaks plain HTTP. For HTTPS, put a proxy such as Caddy or nginx in front of it, with response buffering off. It has to let WebSockets through for listening live.

### Build parakeet-live

It needs Git, CMake and a C++ compiler, and parakeet.cpp at the version it was written for:

```
git clone https://github.com/mudler/parakeet.cpp && cd parakeet.cpp
git checkout 01abde8 && git submodule update --init --recursive
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
  -DCMAKE_PROJECT_parakeet_cpp_INCLUDE=/path/to/syrinx/engines/parakeet-live/build.cmake
cmake --build build --target parakeet-live -j
```

### From tts-server's own voices folder

```
syrinx voice import /path/to/voices
```

This copies each `<name>.wav` with its text in `<name>.txt`, and leaves the folder as it is. It says which ones it couldn't import and why. A voice without a text is for ZONOS only, because Qwen copies a voice from both.

## API

| | Permission |
|---|---|
| `POST /v1/audio/speech` | `speak` |
| `POST /v1/audio/transcriptions` | `speak` |
| `GET /v1/realtime?intent=transcription`, a WebSocket | `speak` |
| `GET /v1/models` | `speak` |
| `GET /v1/audio/voices` | `speak` |
| `POST /v1/audio/voices` | `manage-voices` |
| `DELETE /v1/audio/voices/{name}` | `manage-voices` |
| `GET /health` | no key needed |
| `GET /`, the [dashboard](#dashboard) | `view-dashboard` |

Send the key as `Authorization: Bearer <key>`. Errors are `{"error": {"message", "type"}}` with an error status.

**Speaking** takes `input` and `voice`, and optionally:

- `model`: without it, the voice's default model speaks, or else the server's, or else the first that can use the voice
- `response_format`: `pcm` (24 kHz, 16-bit, mono, sent as it's made; the default) or `wav` (one file)
- for Qwen: `language`, `instructions`, `seed`, `temperature`, `top_k`, `top_p`, `repetition_penalty`, `max_new_tokens`
- for ZONOS: `language`, `seed`, `temperature`, `top_k`, `top_p`, `min_p`, `repetition_penalty`, `condition_values`, `condition_buckets`, `text_normalization`

`language` can be a name such as `English` for both. ZONOS also takes codes such as `en_gb` or `nl`. A field that the model doesn't know is ignored.

`GET /v1/models` lists the default model first, with `loaded` for each. `max_reference_seconds` is the longest recording it can make a voice from, as set in the config, and `needs_transcript` says whether it needs `ref_text` for that. A model that can't make voices from recordings (`can_clone` is false) has neither. A request for one that isn't loaded waits for it, 25 seconds at most, and then gets a 503.

What goes wrong before the first sound is an error status. What goes wrong later cuts the connection. If the client hangs up, the engine stops.

**Listening** takes a form (`multipart/form-data`) with the recording as `file`, and optionally:

- `model`: without it, the first model that listens
- `response_format`: `json` (`{"text": "..."}`; the default) or `text`

Other fields, such as `prompt` and `language`, are accepted and ignored. The recording can be WAV, WebM, Ogg, MP4, MP3, FLAC or something like it, up to `max_upload_mb` and 10 minutes. If nobody speaks in it, the text is empty. In the list of models, `can_transcribe` says which ones listen, and `can_transcribe_live` which ones [listen live](#listening-live). They have no voices and can't speak.

| Status | |
|---|---|
| 400 | the request is wrong, the file isn't sound, or the model doesn't listen |
| 404 | there is no such model |
| 413 | the recording is too large or too long |
| 502 | the engine failed. It isn't the recording's fault, as far as Syrinx can tell |
| 503 | the model is still loading, or too many are waiting; `Retry-After` says when to try again |

```
curl http://localhost:8880/v1/audio/transcriptions -H "Authorization: Bearer $KEY" -F file=@question.webm
```

**From Obsidian**, with the plugin [Whisper](https://github.com/nikdanilov/whisper-obsidian-plugin), set in its settings:

- **API URL**: `http://<server>:8880/v1/audio/transcriptions`
- **API key**: a key that may `speak`
- **Model**: the name of the model that listens, such as `parakeet`, or one of its `aliases`
- **Response format**: `json`

Only Obsidian may do this from a web page, and only listen. Another page can't read the answers.

### Listening live

`GET /v1/realtime?intent=transcription` is a WebSocket that takes sound from a microphone and sends text back while somebody is still speaking. The events are JSON, with the names of OpenAI's realtime transcription. You send:

| | |
|---|---|
| `session.update` | the settings, if you want others. Only before the first sound |
| `input_audio_buffer.append` | `audio`: the next piece of sound, in base64. Any size up to 4 MiB; 100 to 200 ms is good |
| `input_audio_buffer.commit` | the speaker stopped: finish the text |

```json
{"type": "session.update", "session": {"type": "transcription", "audio": {"input": {
  "format": {"type": "audio/pcm", "rate": 24000},
  "transcription": {"model": "parakeet-live", "language": "en"},
  "turn_detection": null}}}}
```

The sound is 16-bit, mono, little-endian, at 24000 Hz or 16000 Hz. Each setting can be left out; these are the defaults, and without a `model` the first that listens live does it. `turn_detection` can only be `null`: you say when the speaker stopped. You get:

| | |
|---|---|
| `session.created` | at once, with the settings |
| `session.updated` | the answer to an update, with the settings in use, once the model is ready for you |
| `conversation.item.input_audio_transcription.delta` | `delta`: new text, which is never taken back |
| `input_audio_buffer.committed` | the answer to a commit |
| `conversation.item.input_audio_transcription.completed` | `transcript`: the whole text, which is exactly the deltas one after the other |
| `error` | `error`: what went wrong, as `message` and `type` |

After a commit the session stays open, and the next sound begins a new item; `item_id` says which one an event is about. An item's text neither begins nor ends with a space, so put one between two items. If nobody spoke, the `transcript` is empty.

**A session takes the model's turn** from its first event until it closes, and not while it is only connected. Sound sent while the model still loads isn't lost. When the model is busy with somebody else, you get an `error` after 3 seconds. Hanging up makes room at once.

**An `error` always ends the session.** The code it is closed with says whose fault it was: 1008 yours, 1011 the server's, 1013 the model is busy, 1001 Syrinx is stopping, and 1000 when it was open for `live_max_minutes` or nothing was sent for `live_idle_seconds`. In the cases of 1001 and 1000 it finishes the text of what it heard first. More than a minute of sound that the model hasn't got to is an error too.

**The key** goes in `Authorization: Bearer`. A web page can't send that with a WebSocket, so it may offer the key as a subprotocol, and is answered with `realtime` alone:

```js
new WebSocket(address, ['realtime', `openai-insecure-api-key.${key}`])
```

A wrong key is a 401 and a web page other than Obsidian a 403, both before the WebSocket opens. Later problems are an `error`.

[examples/listen-live.rs](examples/listen-live.rs) sends a WAV file as fast as it would be spoken, and prints the text with the time it came:

```
SYRINX_KEY=$KEY cargo run --example listen-live -- ws://localhost:8880 question.wav
```

### Adding a voice

`POST /v1/audio/voices` takes `name`, `wav_b64` (a WAV file) and `ref_text` (what is said in the recording). Without `ref_text`, or with a recording longer than 30 seconds, only ZONOS can use the voice. `models` in the list of voices says which can. Optional are `default_model`, `person` (whose voice it is) and `agreed_on` (a date). A `default_model` that can't use the recording is refused, and nothing is saved. Names are kept in lowercase. A name that exists is replaced.

```
curl -N http://localhost:8880/v1/audio/speech -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" -d '{"voice": "duke", "input": "Hello."}' |
  ffplay -f s16le -ar 24000 -ch_layout mono -
```

## Dashboard

Open the server's address in a browser, such as `http://localhost:8880/`, and give it a key that is an `admin`:

```
syrinx key add "My browser" --allow admin
```

![The console: a row for speaking and one for listening, each with its speed, how long it took and the length of the sound for the last requests; below them a request that is being spoken, and the ones before it](docs/images/console.png)

The **Console** has a row for speaking and one for listening. Each shows the speed, the wait for the first sound or for the text, and how long the sound or the recording was, for the last requests. Below that:

- **Requests**: what is being spoken or listened to, what is waiting, and what came before
- **Stats**: the last requests, the best ones, the totals, and charts over time
- **Models**: a row for each, with its state, its memory and its last problem
- **Hardware**: load, power, temperature and memory of NVIDIA cards (if `nvidia-smi` is there), and the processor and memory
- **Logs**: the last 1000 lines, or only the warnings. What the engines print is there for an `admin` only

The **Requests** page lists the last 500 requests. Choose one to see what was sent, how long each part took and what went wrong. `j` and `k` go through them, `/` filters, `1` to `3` change the tab and `c` copies. On the console `1` to `5` do.

![The Requests page: the list, and one recording with what was heard, its length and how long it took](docs/images/request.png)

Both pictures show made-up requests to stand-ins for the engines, so the numbers say nothing about real speed.

The menu at the top says what is loaded. Looking doesn't load a model.

**The totals and the last 500 requests** outlast a restart of Syrinx or of the machine. They are in `stats.json` next to the voices folder, which is written when a request ends, at most once every 5 seconds, and when Syrinx stops. It has the numbers and the names of keys, voices and models, but no text, and not what went wrong, because an engine's message could repeat the text. **Clear all** empties the list and leaves the totals. To count from zero, stop Syrinx and delete the file.

**The text to speak, what was heard** and settings in words, such as `instructions`, can only be seen with an `admin` key, one request at a time. They are never logged or written to a file, and are gone after any restart, also one from the dashboard, and after **Clear all**.

An `admin` can also:

- **load and unload models.** A model that is speaking can't be unloaded. One that was unloaded comes back with the next request for it, also when it's normally kept loaded, and then is kept loaded again.
- **make and revoke keys.** A new key is shown once. The key you are using can't be revoked there.
- **change the config file**, behind the gear.

A key that may only `view-dashboard` sees the rest without the buttons.

The key stays in the browser tab until that is closed. It crosses the network with every update, and the texts you open do too, so use HTTPS where others could listen in. With `require_keys = false` everyone can look at the dashboard, and nobody gets the buttons or the texts.

### Changing the config file there

The editor checks the text while you type, as a start would. Saving keeps the file from before as `syrinx.prev.toml`, and is refused if somebody else changed the file in the meantime. Changes count after a restart, for which there is a button: speech in progress and live sessions get 10 seconds to finish, and models load again. If Syrinx can't work with the new file, it goes on with the settings from before, and the log says why. The gear has a mark while the file differs from what runs.

So that a stolen `admin` key can't run other programs on the machine or open the server to everyone, these can only be changed in the file itself: `adapter`, `program`, `extra_args`, `ffmpeg`, `voices_dir`, `keys_file`, `require_keys`, and the address in `listen`. The port can be changed; clients then need the new one. A new model can be added if it uses the adapter and program of one that is there. Model files have to come from the folders, or folders in them, that models in the file come from already.

The service in [deploy/syrinx.service](deploy/syrinx.service) says what Syrinx needs to be allowed to change its config file. Without that, the dashboard only shows it.

### Good to know

Speed is measured up to the last sound the client took. A client that takes it slowly makes it look lower.

Versions before the dashboard can't read a key file with `view-dashboard` or `admin` in it, and then refuse every key. Revoke such keys before going back to one.

## Keys and voices

`syrinx key add | list | revoke` and `syrinx voice list | import | set | delete` count at once, also while the server runs. One exception: a voice deleted this way can't be used any more, but stays in the engine's memory until the engine restarts. Deleting it through the API clears that too, except from ZONOS, which can't forget a voice before it stops.

Only hashes of the keys are kept, in `keys.json` next to the voices folder. A key may only `speak`, which includes listening, unless you allow `manage-voices`, `view-dashboard` or `admin`, which is everything. Whoever has an `admin` key can make more keys, so give it to nobody else.

Each voice is a folder with the original recording, its text, and the files prepared for each engine. To back up every voice, back up `voices_dir`. The API never gives out a recording, and neither recordings nor spoken text are logged. A recording to listen to is kept in the folder for temporary files until it has been read, and what was heard only in memory. The sound of a live session is never in a file.

## Working on it

```
cargo test
```

The tests start a stand-in for the engines ([examples/fake-tts-server.rs](examples/fake-tts-server.rs)), so they need no model and no GPU, but they do need ffmpeg. On Windows, `sh scripts/check-release.sh` also tests the Linux build, in Docker on a Linux machine that it reaches with the command in `LINUX_TEST_SSH`, such as `ssh me@testing`, and puts both programs in `dist/`.

On Windows, Rust needs a linker: Microsoft's C++ Build Tools, or with the `x86_64-pc-windows-gnu` toolchain a complete MinGW-w64 such as `winget install BrechtSanders.WinLibs.POSIX.MSVCRT`.

**The diagrams** are made with [Archify](https://github.com/tt-a1i/archify) from the `.json` files next to them in [docs/diagrams](docs/diagrams). After a change, run its `finalize` on the file and then its `export-svg.mjs` on the page that makes, with `dark` at the end.

**A release** is a commit with a tag:

1. Put the new number in `Cargo.toml`, and in `CHANGELOG.md` rename **Unreleased** to it, such as `## 0.2.0 (2027-01-31)`.
2. Run `sh scripts/check-release.sh`. It's the only thing that tests the Windows program.
3. Commit both files and `Cargo.lock`, tag that commit with a `v` before the number, such as `v0.2.0`, and push the commit and the tag.

The [release workflow](.gitea/workflows/release.yaml) then runs the tests on Linux, builds both programs and puts them on a release page on Gitea and on GitHub, with the notes from `CHANGELOG.md`. Nothing is published if a test fails, or if the tag, `Cargo.toml` and `CHANGELOG.md` don't name the same version. **Actions → Release → Run workflow** does it again for a tag you name, for example after a new token. It needs a runner with Docker.

For GitHub it also needs a push mirror to the repository there and, in Gitea under **Settings → Actions**, the variable `RELEASE_GITHUB_REPO` with that repository, such as `your-name/syrinx`, and the secret `RELEASE_GITHUB_TOKEN`: a fine-grained GitHub token for only that repository, with **Contents: Read and write**. Without the variable there is only a page on Gitea. To move to another repository, change all three.

Only a build of exactly the tagged commit calls itself `0.2.0`, on the dashboard, in the log and with `syrinx --version`. Any other build adds its commit, as in `0.2.0+2fb57bc`, and `.changed` if the code had changes that weren't committed.

**A new engine** needs an adapter: a file like [src/adapters/qwentts.rs](src/adapters/qwentts.rs) that says how to start the engine, how to tell that it's ready, how to prepare a recording for it and how to ask it to speak, or to listen as [src/adapters/parakeet.rs](src/adapters/parakeet.rs) does. Add it to `build` in [src/adapters/mod.rs](src/adapters/mod.rs). If the engine makes another kind of sound, the adapter turns it into 24 kHz, 16-bit, mono.

| | |
|---|---|
| `src/api.rs` | the HTTP API, and which model speaks |
| `src/live.rs` | listening live: the WebSocket, and what a session goes through |
| `src/engine.rs` | starts, watches and restarts an engine; its queue |
| `src/adapters/` | what is particular to each engine |
| `engines/parakeet-live/` | the engine that listens live, in C++ |
| `src/recording.rs` | turns a recording to listen to into what the engines take |
| `src/voices.rs` | the voice library and the import |
| `src/keys.rs` | API keys |
| `src/stats.rs` | what is remembered of each request, and the file with the numbers |
| `src/logs.rs` | the last lines of the log |
| `src/editor.rs` | what may be changed in the config file from the dashboard |
| `src/dashboard.rs`, `src/dashboard/` | the dashboard, and the page itself |

## License

[MIT](LICENSE)

Engines and models have their own. Parakeet TDT 0.6B v2 is by NVIDIA, under [CC-BY-4.0](https://creativecommons.org/licenses/by/4.0/), which asks you to name them where you use it. Nemotron 3.5 ASR Streaming 0.6B is by NVIDIA too, under [OpenMDW 1.1](https://openmdw.ai/license/1-1/).
