# Changelog

What changed in each release of Syrinx. A release page gets its notes from here.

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
