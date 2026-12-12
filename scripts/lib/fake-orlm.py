#!/usr/bin/env python3
"""Pure-functional (zero-class, stdlib-only) stub ORLM server for offline k3as Llm+Router E2E (TODO 10-1).

Implements the exact ORLM CLI + HTTP wire surface consumed by kubelet::llms and openrusty LLM Router:
  orlm serve --host <H> --port <P> -m <alias>=<path>[@opts] ...
  GET  /health              -> {"status":"ok","port":P,"cuda_visible_devices":"..."}
  GET  /v1/models           -> {"object":"list","data":[{"id":alias,"status":"gpu_resident",...}]}
  GET  /metrics             -> Prometheus text with orlm_requests_inflight 0
  POST /v1/chat/completions -> JSON or SSE stream echoing port, cuda_visible_devices, model, cache_salt
"""

import asyncio
import json
import os
import signal
import sys


def parse_cli(argv: list[str]) -> dict:
    host, port = "127.0.0.1", 9001
    models: list[str] = []
    model_paths: dict[str, str] = {}
    i = 1
    if i < len(argv) and argv[i] == "serve":
        i += 1
    while i < len(argv):
        tok = argv[i]
        if tok == "--host" and i + 1 < len(argv):
            host = argv[i + 1]; i += 2
        elif tok == "--port" and i + 1 < len(argv):
            port = int(argv[i + 1]); i += 2
        elif tok in ("-m", "--model") and i + 1 < len(argv):
            raw = argv[i + 1].split("@", 1)[0]
            if "=" in raw:
                alias, path = raw.split("=", 1)
            else:
                alias, path = raw, raw
            models.append(alias)
            model_paths[alias] = path
            i += 2
        else:
            i += 1
    if not models:
        models.append("fake-orlm")
    return {"host": host, "port": port, "models": models, "model_paths": model_paths}


def make_http_response(status: str, content_type: str, body: bytes) -> bytes:
    head = (
        f"HTTP/1.1 {status}\r\n"
        f"Content-Type: {content_type}\r\n"
        f"Content-Length: {len(body)}\r\n"
        "Connection: close\r\n\r\n"
    ).encode("ascii")
    return head + body


def build_chat_payload(cfg: dict, req_obj: dict, gpu_env: str) -> dict:
    model = req_obj.get("model") or cfg["models"][0]
    salt = req_obj.get("cache_salt") or req_obj.get("prompt_cache_key") or ""
    tag = f"replica={cfg['port']} gpu={gpu_env} salt={salt}"
    return {
        "id": f"chatcmpl-fake-{cfg['port']}",
        "object": "chat.completion",
        "model": model,
        "replica_port": cfg["port"],
        "cuda_visible_devices": gpu_env,
        "cache_salt": salt,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": tag},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 8, "completion_tokens": 4, "total_tokens": 12},
    }


def build_sse_body(cfg: dict, req_obj: dict, gpu_env: str) -> bytes:
    model = req_obj.get("model") or cfg["models"][0]
    salt = req_obj.get("cache_salt") or req_obj.get("prompt_cache_key") or ""
    chunks = [
        {"id": f"chatcmpl-fake-{cfg['port']}", "object": "chat.completion.chunk", "model": model,
         "choices": [{"index": 0, "delta": {"role": "assistant", "content": f"replica={cfg['port']} "}, "finish_reason": None}]},
        {"id": f"chatcmpl-fake-{cfg['port']}", "object": "chat.completion.chunk", "model": model,
         "choices": [{"index": 0, "delta": {"content": f"gpu={gpu_env} salt={salt}"}, "finish_reason": "stop"}]},
    ]
    out = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
    return out.encode("utf-8")


async def handle_client(cfg: dict, gpu_env: str, counter: list[int], reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    try:
        raw_head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10)
        lines = raw_head.decode("latin1").split("\r\n")
        parts = lines[0].split()
        if len(parts) < 2:
            return
        method, full_path = parts[0], parts[1]
        path = full_path.split("?", 1)[0]
        clen = 0
        for ln in lines[1:]:
            if ln.lower().startswith("content-length:"):
                clen = int(ln.split(":", 1)[1].strip())
        body = await asyncio.wait_for(reader.readexactly(clen), timeout=10) if clen > 0 else b""

        if method == "GET" and path == "/health":
            resp = make_http_response("200 OK", "application/json", json.dumps({
                "status": "ok",
                "port": cfg["port"],
                "cuda_visible_devices": gpu_env,
                "max_context_tokens": 32768,
            }).encode("utf-8"))
        elif method == "GET" and path == "/v1/models":
            resp = make_http_response("200 OK", "application/json", json.dumps({
                "object": "list",
                "data": [
                    {"id": m, "object": "model", "status": "gpu_resident", "in_host_ram": True}
                    for m in cfg["models"]
                ],
            }).encode("utf-8"))
        elif method == "GET" and path == "/metrics":
            txt = (
                "# TYPE orlm_requests_inflight gauge\n"
                "orlm_requests_inflight 0\n"
                "# TYPE orlm_requests_total counter\n"
                f"orlm_requests_total {counter[0]}\n"
            ).encode("utf-8")
            resp = make_http_response("200 OK", "text/plain; version=0.0.4", txt)
        elif method == "POST" and path == "/v1/chat/completions":
            counter[0] += 1
            req_obj = json.loads(body.decode("utf-8")) if body else {}
            if req_obj.get("stream"):
                sse = build_sse_body(cfg, req_obj, gpu_env)
                resp = make_http_response("200 OK", "text/event-stream", sse)
            else:
                payload = build_chat_payload(cfg, req_obj, gpu_env)
                resp = make_http_response("200 OK", "application/json", json.dumps(payload).encode("utf-8"))
        else:
            resp = make_http_response("404 Not Found", "application/json", b'{"error":"not found"}')

        writer.write(resp)
        await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
            await writer.wait_closed()
        except Exception:
            pass


async def run_server(cfg: dict) -> None:
    gpu_env = os.environ.get("CUDA_VISIBLE_DEVICES", "")
    counter = [0]
    stop_ev = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        try:
            loop.add_signal_handler(sig, stop_ev.set)
        except NotImplementedError:
            pass
    srv = await asyncio.start_server(
        lambda r, w: handle_client(cfg, gpu_env, counter, r, w),
        cfg["host"], cfg["port"], reuse_address=True,
    )
    async with srv:
        await stop_ev.wait()


def main() -> int:
    cfg = parse_cli(sys.argv)
    asyncio.run(run_server(cfg))
    return 0


if __name__ == "__main__":
    sys.exit(main())
