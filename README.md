# Syrinx

A self-hosted speech server. It runs text-to-speech engines behind one OpenAI-style API, with API keys and a library of voices made from recordings.

The server is written in Rust and is the only part on the network. Each engine is a program of its own that listens on this machine only. Syrinx starts it, watches it, starts it again when it stops, and lets requests wait their turn.

It works with two engines:

| Adapter | Engine | Needs for a voice |
|---|---|---|
| `qwentts` | [qwentts.cpp](https://github.com/ServeurpersoCom/qwentts.cpp)'s `tts-server` with a Qwen3-TTS Base model | up to 30 seconds and what is said in it |
| `zonos3` | [ZONOS3-Mini](https://github.com/Zyphra/ZONOS3-Mini/tree/main/servers/ggml)'s `zonos3-server`, and ffmpeg | up to 60 seconds |

A model is either kept loaded or loaded on demand. One that is kept loaded says a word in each voice when it starts, so that the first reply isn't slow. One that is loaded on demand is started by the first request, stops after ten minutes without one, and makes room when another needs its memory.

## Set it up

You need the `syrinx` program and at least one engine with its models. For `tts-server` those are a **base** talker and the tokenizer; for `zonos3-server`, `backbone-ptq.gguf`, `zac-keep2.gguf` and `spk-encoder.gguf`. Syrinx doesn't download engines or models.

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

Syrinx speaks plain HTTP. For HTTPS, put a proxy such as Caddy or nginx in front of it, with response buffering off.

### From tts-server's own voices folder

```
syrinx voice import /path/to/voices
```

This copies each `<name>.wav` with its text in `<name>.txt`, and leaves the folder as it is. It says which ones it couldn't import and why. A voice without a text is for ZONOS only, because Qwen copies a voice from both.

## API

| | Permission |
|---|---|
| `POST /v1/audio/speech` | `speak` |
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

`GET /v1/models` lists the default model first, with `loaded` for each. A request for one that isn't loaded waits for it, 25 seconds at most, and then gets a 503.

What goes wrong before the first sound is an error status. What goes wrong later cuts the connection. If the client hangs up, the engine stops.

**Adding a voice** takes `name`, `wav_b64` (a WAV file) and `ref_text` (what is said in the recording). Without `ref_text`, or with a recording longer than 30 seconds, only ZONOS can use the voice. `models` in the list of voices says which can. Optional are `default_model`, `person` (whose voice it is) and `agreed_on` (a date). Names are kept in lowercase. A name that exists is replaced.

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

**Requests** shows what is being spoken and what is waiting, and for the last 500 requests how long the first sound took, how fast sound was made and what went wrong. **Models** has a row for each model, with its state, its memory and its last problem. The menu at the top right says what is loaded on every page. Looking doesn't load a model. The history is kept in memory, so it's empty after a restart. The text to speak is never part of it.

An `admin` can also:

- **load and unload models.** A model that is speaking can't be unloaded. One that was unloaded comes back with the next request for it, also when it's normally kept loaded, and then is kept loaded again.
- **make and revoke keys.** A new key is shown once. The key you are using can't be revoked there.

A key that may only `view-dashboard` sees the same without the buttons and the list of keys.

The key stays in the browser tab until that is closed. It crosses the network with every update, so use HTTPS where others could listen in. With `require_keys = false` everyone can look at the dashboard, and nobody gets the buttons.

Speed is measured up to the last sound the client took. A client that takes it slowly makes it look lower. Memory on a graphics card is shown for NVIDIA cards, if `nvidia-smi` is there.

Versions before the dashboard can't read a key file with `view-dashboard` or `admin` in it, and then refuse every key. Revoke such keys before going back to one.

## Keys and voices

`syrinx key add | list | revoke` and `syrinx voice list | import | set | delete` count at once, also while the server runs. One exception: a voice deleted this way can't be used any more, but stays in the engine's memory until the engine restarts. Deleting it through the API clears that too, except from ZONOS, which can't forget a voice before it stops.

Only hashes of the keys are kept, in `keys.json` next to the voices folder. A key may only `speak` unless you allow `manage-voices`, `view-dashboard` or `admin`, which is everything. Whoever has an `admin` key can make more keys, so give it to nobody else.

Each voice is a folder with the original recording, its text, and the files prepared for each engine. To back up every voice, back up `voices_dir`. The API never gives out a recording, and neither recordings nor spoken text are logged.

## Working on it

```
cargo test
```

The tests start a stand-in for the engines ([examples/fake-tts-server.rs](examples/fake-tts-server.rs)), so they need no model and no GPU. On Windows, `sh scripts/check-release.sh` also tests the Linux build in WSL and puts both programs in `dist/`.

On Windows, Rust needs a linker: Microsoft's C++ Build Tools, or with the `x86_64-pc-windows-gnu` toolchain a complete MinGW-w64 such as `winget install BrechtSanders.WinLibs.POSIX.MSVCRT`.

**A new engine** needs an adapter: a file like [src/adapters/qwentts.rs](src/adapters/qwentts.rs) that says how to start the engine, how to tell that it's ready, how to prepare a recording for it and how to ask it to speak. Add it to `build` in [src/adapters/mod.rs](src/adapters/mod.rs). If the engine makes another kind of sound, the adapter turns it into 24 kHz, 16-bit, mono.

| | |
|---|---|
| `src/api.rs` | the HTTP API, and which model speaks |
| `src/engine.rs` | starts, watches and restarts an engine; its queue |
| `src/adapters/` | what is particular to each engine |
| `src/voices.rs` | the voice library and the import |
| `src/keys.rs` | API keys |
| `src/stats.rs` | what is remembered of each request |
| `src/dashboard.rs`, `src/dashboard/` | the dashboard, and the page itself |

## License

[MIT](LICENSE)
