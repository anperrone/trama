#!/usr/bin/env python3
"""A minimal MCP server over stdio for the tests: one tool, `shout`, that upper-cases text."""
import json
import sys


def reply(request_id, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    method, request_id = message.get("method"), message.get("id")
    if request_id is None:
        continue  # a notification: nothing to answer
    if method == "initialize":
        reply(request_id, {
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1.0"},
        })
    elif method == "tools/list":
        reply(request_id, {"tools": [{
            "name": "shout",
            "description": "Upper-case the given text.",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            },
        }]})
    elif method == "tools/call":
        text = message["params"]["arguments"]["text"]
        reply(request_id, {"content": [{"type": "text", "text": text.upper()}]})
    else:
        reply(request_id, {})
