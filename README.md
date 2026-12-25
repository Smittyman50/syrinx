# Syrinx

A self-hosted speech server. It runs text-to-speech engines behind one OpenAI-style API, with API keys and a library of voices made from recordings.

The server is written in Rust and is the only part on the network. Each engine is a program of its own that listens on this machine only. Syrinx starts it, watches it, starts it again when it stops, and lets requests wait their turn.

This is the first version: one or more engines of one kind, [qwentts.cpp](https://github.com/ServeurpersoCom/qwentts.cpp)'s `tts-server` with a Qwen3-TTS Base model. Engines are always loaded.

## Set it up

You need the `syrinx` program, qwentts.cpp's `tts-server`, and two model files: a **base** talker and the tokenizer. Syrinx doesn't download engines or models.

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

This copies each `<name>.wav` with its text in `<name>.txt`, and leaves the folder as it is. It says which ones it couldn't import and why. A voice without a text needs one, because Qwen copies a voice from both.

## API

| | Permission |
|---|---|
| `POST /v1/audio/speech` | `speak` |
| `GET /v1/models` | `speak` |
| `GET /v1/audio/voices` | `speak` |
| `POST /v1/audio/voices` | `manage-voices` |
| `DELETE /v1/audio/voices/{name}` | `manage-voices` |
| `GET /health` | no key needed |

Send the key as `Authorization: Bearer <key>`. Errors are `{"error": {"message", "type"}}` with an error status.

**Speaking** takes `input` and `voice`, and optionally:

- `model`: without it, the voice's default model speaks, or else the server's
- `response_format`: `pcm` (24 kHz, 16-bit, mono, sent as it's made; the default) or `wav` (one file)
- for Qwen: `language`, `instructions`, `seed`, `temperature`, `top_k`, `top_p`, `repetition_penalty`, `max_new_tokens`

What goes wrong before the first sound is an error status. What goes wrong later cuts the connection. If the client hangs up, the engine stops.

**Adding a voice** takes `name`, `ref_text` (what is said in the recording) and `wav_b64` (a WAV file, 30 seconds at most for Qwen). Optional are `default_model`, `person` (whose voice it is) and `agreed_on` (a date). Names are kept in lowercase. A name that exists is replaced.

```
curl -N http://localhost:8880/v1/audio/speech -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" -d '{"voice": "duke", "input": "Hello."}' |
  ffplay -f s16le -ar 24000 -ch_layout mono -
```

## Keys and voices

`syrinx key add | list | revoke` and `syrinx voice list | import | set | delete` count at once, also while the server runs. One exception: a voice deleted this way can't be used any more, but stays in the engine's memory until the engine restarts. Deleting it through the API clears that too.

Only hashes of the keys are kept, in `keys.json` next to the voices folder. A key may only `speak` unless you allow `manage-voices`.

Each voice is a folder with the original recording, its text, and the files prepared for each engine. To back up every voice, back up `voices_dir`. The API never gives out a recording, and neither recordings nor spoken text are logged.

## Working on it

```
cargo test
```

The tests start a stand-in for `tts-server` ([examples/fake-tts-server.rs](examples/fake-tts-server.rs)), so they need no model and no GPU. On Windows, `sh scripts/check-release.sh` also tests the Linux build in WSL and puts both programs in `dist/`.

On Windows, Rust needs a linker: Microsoft's C++ Build Tools, or with the `x86_64-pc-windows-gnu` toolchain a complete MinGW-w64 such as `winget install BrechtSanders.WinLibs.POSIX.MSVCRT`.

**A new engine** needs an adapter: a file like [src/adapters/qwentts.rs](src/adapters/qwentts.rs) that says how to start the engine, how to tell that it's ready, how to prepare a recording for it and how to ask it to speak. Add it to `build` in [src/adapters/mod.rs](src/adapters/mod.rs). If the engine makes another kind of sound, the adapter turns it into 24 kHz, 16-bit, mono.

| | |
|---|---|
| `src/api.rs` | the HTTP API, and which model speaks |
| `src/engine.rs` | starts, watches and restarts an engine; its queue |
| `src/adapters/` | what is particular to each engine |
| `src/voices.rs` | the voice library and the import |
| `src/keys.rs` | API keys |

## License

[MIT](LICENSE)
