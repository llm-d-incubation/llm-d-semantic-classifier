#!/usr/bin/env python3
"""OpenAI-shaped endpoint simulator with a configured latency.

Stands in for the vllm-vcr mocks the v0.2 campaign used. The point of the
endpoint in a ROUTING benchmark is to be identifiable and not to be the
bottleneck: two tiers deliberately latency-separated (small ~5ms, large ~200ms)
so each request's DESTINATION is readable straight off its own latency, which
lets routing coverage be COUNTED per arm rather than assumed.

asyncio, not http.server: the delay must be a cheap await, or the simulator
becomes the thing under test.
"""
import asyncio, json, os, time

TTFT_MS = float(os.environ.get("MOCK_TTFT_MS", "5"))
PORT = int(os.environ.get("PORT", "8000"))
NAME = os.environ.get("TIER", "small")
COUNT = {"n": 0}

BODY = json.dumps({
    "id": "chatcmpl-sim", "object": "chat.completion", "model": NAME,
    "choices": [{"index": 0, "finish_reason": "stop",
                 "message": {"role": "assistant", "content": f"[{NAME}]"}}],
    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
}).encode()


async def handle(reader, writer):
    try:
        while True:
            line = await reader.readline()
            if not line:
                break
            headers, clen = [], 0
            while True:
                h = await reader.readline()
                if h in (b"\r\n", b"", b"\n"):
                    break
                headers.append(h)
                if h.lower().startswith(b"content-length:"):
                    clen = int(h.split(b":")[1].strip())
            if clen:
                await reader.readexactly(clen)
            if TTFT_MS:
                await asyncio.sleep(TTFT_MS / 1000.0)
            COUNT["n"] += 1
            writer.write(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                         b"X-Tier: " + NAME.encode() + b"\r\nContent-Length: "
                         + str(len(BODY)).encode() + b"\r\n\r\n" + BODY)
            await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass


async def stats():
    last, t0 = 0, time.time()
    while True:
        await asyncio.sleep(10)
        n, t = COUNT["n"], time.time()
        print(f"endpoint[{NAME}] served={n} rate={(n-last)/(t-t0):.1f}/s", flush=True)
        last, t0 = n, t


async def main():
    srv = await asyncio.start_server(handle, "0.0.0.0", PORT, backlog=4096)
    print(f"endpoint[{NAME}] listening :{PORT} ttft={TTFT_MS}ms", flush=True)
    asyncio.create_task(stats())
    async with srv:
        await srv.serve_forever()

asyncio.run(main())
