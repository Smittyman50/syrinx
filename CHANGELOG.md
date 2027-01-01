# Changelog

What changed in each release of Syrinx. A release page gets its notes from here.

## Unreleased

- Turns speech into text: `POST /v1/audio/transcriptions`, with NVIDIA's Parakeet on parakeet.cpp. A key that may `speak` may use it too
- Turns speech into text while somebody is still speaking: a WebSocket at `GET /v1/realtime?intent=transcription`, with the event names of OpenAI's realtime transcription and NVIDIA's Nemotron 3.5 ASR Streaming. Its engine, `parakeet-live`, is in `engines/`
- Obsidian's Whisper plugin can send recordings to it: `POST /v1/audio/transcriptions` answers Obsidian's question whether its page may (CORS)
- `GET /v1/models` says with `can_transcribe` which models listen, and with `can_transcribe_live` which ones listen live
- The dashboard shows what was listened to, how long it was and how long that took, with readouts and charts of its own next to those of speaking. Only an `admin` can see the text
- The totals and the last 500 requests on the dashboard outlast a restart. They are saved in `stats.json` next to the voices folder, without any text

## 0.1.1 (2026-12-26)

- `GET /v1/models` says how long a recording each model can make a voice from, and whether it needs what is said in it
- The dashboard shows memory in GiB

## 0.1.0 (2026-12-25)

The first release of Syrinx, a self-hosted speech server with one OpenAI-style API.

- Speaks with Qwen3-TTS (qwentts.cpp) and ZONOS3-Mini, loaded all the time or on demand
- API keys with permissions, and a library of voices made from recordings
- A dashboard with requests, speed, models, hardware, logs, keys and a config editor
- The dashboard, the log and `syrinx --version` show which release is running

Engines and models are not included. The README says how to set it up.
