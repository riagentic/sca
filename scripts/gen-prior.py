#!/usr/bin/env python3
"""Generate the built-in cm2 prior shards in src/prior/.

The shards are synthetic samples of common text shapes — log lines, prose,
JSON, CSV, key=value — so a small segment can start its context-mixing
model warm instead of cold. Fixed seed, stdlib only: running this script
reproduces the committed .bin files byte for byte.

    python3 scripts/gen-prior.py
"""

import itertools
import random
from pathlib import Path

SHARD = 64 * 1024
OUT = Path(__file__).resolve().parent.parent / "src" / "prior"

LEVELS = ["INFO", "WARN", "ERROR", "DEBUG", "TRACE"]
SERVICES = ["api", "auth", "db", "cache", "worker", "gateway", "indexer"]
ACTIONS = ["login", "logout", "flush", "sync", "poll", "compact", "reindex"]
WORDS = [
    "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog",
    "compression", "archive", "segment", "chunk", "ratio", "bytes",
    "model", "context", "match", "reference", "delta", "verify",
    "policy", "engine", "stream", "window", "dictionary", "throughput",
]


def log_line(rng: random.Random) -> str:
    kind = rng.randrange(3)
    ts = "2026-%02d-%02dT%02d:%02d:%02d.%03dZ" % (
        1 + rng.randrange(12), 1 + rng.randrange(28), rng.randrange(24),
        rng.randrange(60), rng.randrange(60), rng.randrange(1000),
    )
    svc = rng.choice(SERVICES)
    if kind == 0:
        return "%s  %-5s [svc-%s-%02d] request_id=%08x method=%s path=/v1/%s status=%d duration_ms=%d" % (
            ts, rng.choice(LEVELS), svc, rng.randrange(8), rng.getrandbits(32),
            rng.choice(["GET", "POST", "PUT", "DELETE"]), rng.choice(ACTIONS),
            rng.choice([200, 201, 204, 400, 404, 500]), rng.randrange(1, 900),
        )
    if kind == 1:
        return "%s %-5s %s: %s (active=%d max=%d waiting=%d)" % (
            ts, rng.choice(LEVELS), svc + "-pool",
            rng.choice(["connection pool saturated", "queue depth rising",
                        "cache hit ratio low", "replication lag"]),
            rng.randrange(1, 64), 64, rng.randrange(0, 32),
        )
    return "%s %s %s[%d]: %s %s" % (
        ts[:10].replace("-", " "), ts[11:19], svc, rng.randrange(9999),
        rng.choice(["Started", "Stopped", "Reloaded", "Failed"]),
        rng.choice(["Session %d of user guest." % rng.randrange(999),
                    "Unit %s.service." % svc, "Snapshot of %s created." % svc]),
    )


def prose(rng: random.Random) -> str:
    n = rng.randrange(12, 30)
    sent = " ".join(rng.choice(WORDS) for _ in range(n)).capitalize()
    return sent + "."


def json_line(rng: random.Random) -> str:
    return (
        '{"id": %d, "ts": "2026-%02d-%02dT00:00:00Z", "level": "%s", '
        '"service": "%s", "action": "%s", "latency_ms": %.2f, "ok": %s, '
        '"meta": {"region": "eu-%d", "replica": %d}}'
    ) % (
        rng.randrange(1, 10**6), 1 + rng.randrange(12), 1 + rng.randrange(28),
        rng.choice(["info", "warn", "error", "debug"]), rng.choice(SERVICES),
        rng.choice(ACTIONS), rng.random() * 500,
        "true" if rng.random() < 0.9 else "false",
        rng.randrange(1, 4), rng.randrange(1, 4),
    )


def csv_line(rng: random.Random) -> str:
    return "%s,%s,%s,%.2f,%s,%d" % (
        "2026-%02d-%02d" % (1 + rng.randrange(12), 1 + rng.randrange(28)),
        rng.choice(LEVELS).lower(), rng.choice(SERVICES),
        rng.random() * 500, "true" if rng.random() < 0.9 else "false",
        rng.randrange(1, 10**5),
    )


def kv_line(rng: random.Random) -> str:
    return "id=%d ts=2026-%02d-%02d level=%s service=%s action=%s latency_ms=%.2f ok=%s" % (
        rng.randrange(1, 10**6), 1 + rng.randrange(12), 1 + rng.randrange(28),
        rng.choice(LEVELS).lower(), rng.choice(SERVICES),
        rng.choice(ACTIONS), rng.random() * 500,
        "true" if rng.random() < 0.9 else "false",
    )


def fill(rng: random.Random, parts) -> bytes:
    out = bytearray()
    gen = itertools.cycle(parts)
    while len(out) < SHARD:
        out.extend((next(gen)(rng) + "\n").encode())
    return bytes(out[:SHARD])


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    text_rng = random.Random(20260101)
    struct_rng = random.Random(20260202)
    # Text shard: mostly log lines, some prose.
    (OUT / "shard-text.bin").write_bytes(
        fill(text_rng, [lambda r: log_line(r)] * 7 + [prose])
    )
    # Structured shard: JSON, CSV and key=value lines.
    (OUT / "shard-struct.bin").write_bytes(
        fill(struct_rng, [json_line, json_line, csv_line, kv_line])
    )
    for name in ("shard-text.bin", "shard-struct.bin"):
        p = OUT / name
        print(f"{p}: {p.stat().st_size} bytes")


if __name__ == "__main__":
    main()