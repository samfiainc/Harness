#!/usr/bin/env python3
"""A minimal Model Context Protocol server over stdio, using only the standard library.

It offers two tools:

  add         add two numbers
  word_count  count the words in a piece of text

The transport is newline-delimited JSON-RPC 2.0: one message per line on
standard input, one reply per line on standard output. Anything a server
wants a person to read must go to standard error, never standard output.
"""
import json
import sys

PROTOCOL_VERSION = "2025-06-18"

TOOLS = [
    {
        "name": "add",
        "description": "Add two numbers and return the sum.",
        "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
            "required": ["a", "b"],
        },
    },
    {
        "name": "word_count",
        "description": "Count the whitespace-separated words in a piece of text.",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
]


def call_tool(name, arguments):
    """Return the text of a successful call, or raise ValueError with a message for the model."""
    if name == "add":
        a, b = arguments.get("a"), arguments.get("b")
        if not all(isinstance(value, (int, float)) and not isinstance(value, bool) for value in (a, b)):
            raise ValueError("`a` and `b` must both be numbers")
        return str(a + b)
    if name == "word_count":
        text = arguments.get("text")
        if not isinstance(text, str):
            raise ValueError("`text` must be a string")
        return str(len(text.split()))
    raise ValueError(f"unknown tool: {name}")


def handle(method, params):
    """Return the result for a request, or raise KeyError for an unknown method."""
    if method == "initialize":
        return {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "demo", "version": "1.0.0"},
            "instructions": "Use `add` for arithmetic and `word_count` to measure text.",
        }
    if method == "ping":
        return {}
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call":
        try:
            text = call_tool(params.get("name"), params.get("arguments") or {})
            return {"content": [{"type": "text", "text": text}]}
        except ValueError as error:
            # A tool-level failure is a normal result flagged with isError, so
            # the model can read the message and correct itself.
            return {"content": [{"type": "text", "text": str(error)}], "isError": True}
    raise KeyError(method)


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except ValueError:
            continue  # not JSON-RPC; ignore it
        if not isinstance(message, dict) or "id" not in message:
            continue  # a notification (for example notifications/initialized) needs no reply
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        try:
            reply["result"] = handle(message.get("method"), message.get("params") or {})
        except KeyError:
            reply["error"] = {"code": -32601, "message": f"method not found: {message.get('method')}"}
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()
    print("demo MCP server: input closed, exiting", file=sys.stderr)


if __name__ == "__main__":
    main()
