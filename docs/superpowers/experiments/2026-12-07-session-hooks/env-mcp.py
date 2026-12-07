#!/usr/bin/env python3
"""Minimal stdio MCP server: dumps its environment and ancestry, offers no tools.

Writes $HOOKEXP_LOG/mcp-env-<pid>.txt at start, then answers the MCP
handshake so Claude Code keeps it running for the whole session.
"""
import json
import os
import subprocess
import sys

log = os.environ.get("HOOKEXP_LOG", "/tmp/hookexp-log")
os.makedirs(log, exist_ok=True)
with open(os.path.join(log, f"mcp-env-{os.getpid()}.txt"), "w") as f:
    f.write(f"pid={os.getpid()} ppid={os.getppid()}\n")
    f.write(subprocess.run(["ps", "-o", "pid=,ppid=,command=", "-p", str(os.getppid())],
                           capture_output=True, text=True).stdout)
    for k in sorted(os.environ):
        f.write(f"{k}={os.environ[k]}\n")

for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": msg.get("params", {}).get("protocolVersion", "2024-11-05"),
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "envprobe", "version": "0"}}
    elif method == "tools/list":
        result = {"tools": []}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
