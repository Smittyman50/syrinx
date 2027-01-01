// parakeet-live: turns speech into text while it is still being spoken, with parakeet.cpp's streaming C API.
// Made for Syrinx, which starts it and is the only one that talks to it. Built with build.cmake, next to this.
//
//   GET    /health                            {"status":"ok","program":"parakeet-live","instance":...}
//   POST   /sessions?language=en              {"id":"1"}
//   POST   /sessions/{id}/sound               16 kHz, 16-bit, mono, little-endian samples -> {"text":"new text"}
//   POST   /sessions/{id}/finish              {"text":"the rest"}, and the session begins afresh
//   DELETE /sessions/{id}
//
// Text is only ever added to, never changed. Each answer comes when its sound has been dealt with, so whoever
// sends it knows how far this is. Each POST and DELETE needs a Content-Length, also when it's 0: without one,
// httplib waits 5 seconds for a body. It never prints what it hears, and keeps nothing on disk.

#include "httplib.h"

#include "ggml_graph.hpp"  // pk::set_num_threads, pk::shutdown_backend
#include "parakeet_capi.h"

#include <atomic>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

namespace {

httplib::Server* g_server = nullptr;
void on_signal(int) { if (g_server) g_server->stop(); }

// The most sound in one request: a minute.
constexpr size_t kMaxBody = 60 * 16000 * 2;

// The model only gives its last words once it has heard a little more. Silence, in samples.
constexpr int kTail = 8000;

std::string json_string(const std::string& text) {
    std::string out = "\"";
    for (unsigned char c : text) {
        if (c == '"' || c == '\\') { out += '\\'; out += (char)c; }
        else if (c < 0x20) { char code[8]; std::snprintf(code, sizeof code, "\\u%04x", c); out += code; }
        else out += (char)c;
    }
    return out + "\"";
}

struct Session {
    parakeet_stream* stream = nullptr;
    bool heard = false;      // whether it got any sound since it began afresh
    std::string rest;        // the first bytes of a character of which the others are still to come
    ~Session() { parakeet_capi_stream_free(stream); }
};

// How many bytes at the end belong to a character that isn't complete. A model's pieces can split one.
size_t incomplete(const std::string& s) {
    for (size_t back = 1; back <= 3 && back <= s.size(); ++back) {
        const unsigned char c = (unsigned char)s[s.size() - back];
        if ((c & 0xC0) == 0x80) continue;
        const size_t length = c >= 0xF0 ? 4 : c >= 0xE0 ? 3 : c >= 0xC0 ? 2 : 1;
        return length > back ? back : 0;
    }
    return 0;
}

void usage() {
    std::fprintf(stderr, "usage: parakeet-live --model <gguf> [--host 127.0.0.1] [--port 8080] [--threads N]\n"
                         "                     [--sessions N] [--instance <name>]\n");
}

}  // namespace

int main(int argc, char** argv) {
    std::string model, host = "127.0.0.1", instance;
    int port = 8080, threads = 0, most = 1;
    for (int i = 1; i < argc; ++i) {
        const std::string a = argv[i];
        if (a == "-h" || a == "--help") { usage(); return 0; }
        if (a != "--model" && a != "--host" && a != "--port" && a != "--threads" && a != "--sessions" && a != "--instance") {
            std::fprintf(stderr, "unknown arg: %s\n", a.c_str());
            usage();
            return 2;
        }
        if (++i >= argc) { std::fprintf(stderr, "missing value for %s\n", a.c_str()); return 2; }
        const std::string value = argv[i];
        if (a == "--model") model = value;
        else if (a == "--host") host = value;
        else if (a == "--instance") instance = value;
        else if (a == "--port") port = std::atoi(value.c_str());
        else if (a == "--threads") threads = std::atoi(value.c_str());
        else most = std::atoi(value.c_str());
    }
    if (model.empty() || most < 1) { usage(); return 2; }

    if (threads > 0) pk::set_num_threads(threads);
    parakeet_ctx* ctx = parakeet_capi_load(model.c_str());
    if (!ctx) {
        std::fprintf(stderr, "parakeet-live: can't load the model: %s\n", parakeet_capi_load_error());
        pk::shutdown_backend();
        return 1;
    }
    if (parakeet_capi_stream_kind(ctx) == PARAKEET_STREAM_KIND_NONE) {
        std::fprintf(stderr, "parakeet-live: this model can't listen live, only to whole recordings\n");
        parakeet_capi_free(ctx);
        pk::shutdown_backend();
        return 1;
    }

    // One thing at a time: the library has one compute backend, and one place for its last error.
    std::mutex busy;
    std::mutex listed;
    std::map<std::string, std::shared_ptr<Session>> sessions;
    unsigned long long made = 0;

    auto fail = [](httplib::Response& res, int status, const std::string& why) {
        res.status = status;
        res.set_content("{\"error\":{\"message\":" + json_string(why) + "}}", "application/json");
    };
    auto find = [&](const httplib::Request& req) -> std::shared_ptr<Session> {
        std::lock_guard<std::mutex> lock(listed);
        auto it = sessions.find(req.matches[1]);
        return it == sessions.end() ? nullptr : it->second;
    };
    // Add what the library returned to `text`. False if it failed.
    auto take = [](char* got, std::string& text) {
        if (!got) return false;
        text += got;
        parakeet_capi_free_string(got);
        return true;
    };
    auto answer = [](httplib::Response& res, const std::string& text) {
        res.set_content("{\"text\":" + json_string(text) + "}", "application/json");
    };

    httplib::Server server;
    g_server = &server;
    std::signal(SIGINT, on_signal);
    std::signal(SIGTERM, on_signal);
    server.set_payload_max_length(kMaxBody);
    server.set_tcp_nodelay(true);
    server.new_task_queue = [most] { return new httplib::ThreadPool((size_t)most * 2 + 2); };

    server.Get("/health", [&](const httplib::Request&, httplib::Response& res) {
        res.set_content("{\"status\":\"ok\",\"program\":\"parakeet-live\",\"instance\":" + json_string(instance) + "}",
                        "application/json");
    });

    server.Post("/sessions", [&](const httplib::Request& req, httplib::Response& res) {
        const std::string language = req.get_param_value("language");
        std::lock_guard<std::mutex> work(busy);
        {
            std::lock_guard<std::mutex> lock(listed);
            if ((int)sessions.size() >= most) return fail(res, 503, "every session is in use");
        }
        auto session = std::make_shared<Session>();
        session->stream = parakeet_capi_stream_begin_lang(ctx, language.c_str());
        if (!session->stream) return fail(res, 400, parakeet_capi_last_error(ctx));
        std::lock_guard<std::mutex> lock(listed);
        const std::string id = std::to_string(++made);
        sessions[id] = session;
        res.set_content("{\"id\":" + json_string(id) + "}", "application/json");
    });

    server.Post(R"(/sessions/(\d+)/sound)", [&](const httplib::Request& req, httplib::Response& res) {
        auto session = find(req);
        if (!session) return fail(res, 404, "there is no such session");
        if (req.body.size() % 2) return fail(res, 400, "half a sample");
        std::vector<float> pcm(req.body.size() / 2);
        for (size_t i = 0; i < pcm.size(); ++i) {
            const unsigned low = (unsigned char)req.body[2 * i], high = (unsigned char)req.body[2 * i + 1];
            pcm[i] = (float)(int16_t)(low | high << 8) / 32768.0f;
        }
        std::lock_guard<std::mutex> work(busy);
        std::string text = std::move(session->rest);
        session->rest.clear();
        if (!pcm.empty()) session->heard = true;
        if (!take(parakeet_capi_stream_feed(session->stream, pcm.data(), (int)pcm.size(), nullptr), text))
            return fail(res, 500, parakeet_capi_last_error(ctx));
        const size_t cut = text.size() - incomplete(text);
        session->rest = text.substr(cut);
        answer(res, text.substr(0, cut));
    });

    server.Post(R"(/sessions/(\d+)/finish)", [&](const httplib::Request& req, httplib::Response& res) {
        auto session = find(req);
        if (!session) return fail(res, 404, "there is no such session");
        std::lock_guard<std::mutex> work(busy);
        std::string text = std::move(session->rest);
        session->rest.clear();
        if (session->heard) {
            const std::vector<float> silence(kTail, 0.0f);
            if (!take(parakeet_capi_stream_feed(session->stream, silence.data(), kTail, nullptr), text) ||
                !take(parakeet_capi_stream_finalize(session->stream), text))
                return fail(res, 500, parakeet_capi_last_error(ctx));
            if (parakeet_capi_stream_reset(session->stream) != 0) return fail(res, 500, parakeet_capi_last_error(ctx));
            session->heard = false;
        }
        answer(res, text.substr(0, text.size() - incomplete(text)));
    });

    server.Delete(R"(/sessions/(\d+))", [&](const httplib::Request& req, httplib::Response& res) {
        std::shared_ptr<Session> session;
        // Whatever it's doing for this session ends first, so that the next one finds everything free.
        std::lock_guard<std::mutex> work(busy);
        {
            std::lock_guard<std::mutex> lock(listed);
            auto it = sessions.find(req.matches[1]);
            if (it != sessions.end()) { session = it->second; sessions.erase(it); }
        }
        if (!session) return fail(res, 404, "there is no such session");
        res.set_content("{\"status\":\"closed\"}", "application/json");
    });

    std::fprintf(stderr, "parakeet-live: listening on %s:%d\n", host.c_str(), port);
    const bool ok = server.listen(host, port);
    g_server = nullptr;
    sessions.clear();
    parakeet_capi_free(ctx);
    pk::shutdown_backend();
    if (!ok) { std::fprintf(stderr, "parakeet-live: can't listen on %s:%d\n", host.c_str(), port); return 1; }
    return 0;
}
