# Example: a minimal MCP server

[`server.py`](server.py) is a complete [Model Context Protocol](https://modelcontextprotocol.io) server over stdio in about a hundred lines of Python, with no dependencies beyond the standard library. [`.mcp.json`](.mcp.json) registers it for this directory as the server `demo`.

It offers two tools, which Harness exposes to the model as:

| Tool | Arguments | Returns |
| --- | --- | --- |
| `mcp__demo__add` | `a`, `b` (numbers) | their sum |
| `mcp__demo__word_count` | `text` (string) | the number of words |

Configuration, trust, and limits are covered in the [guide](../../docs/guide/mcp.md).

Requirements: `python3` on your `PATH`.

## Try it offline

Run this from the repository root after `cargo build -p harness`. It uses a throwaway state directory and needs no API key.

```sh
HARNESS=$PWD/target/debug/harness
DEMO=$(mktemp -d)
cp -R examples/mcp "$DEMO/ws" && mkdir "$DEMO/data"
cd "$DEMO/ws"
export HARNESS_DATA_DIR="$DEMO/data"

"$HARNESS" mcp list
```

```text
demo [stdio] needs trust (run `harness mcp trust demo`)
```

A server defined by a project is a command from a repository, so it is not started until you approve it:

```sh
"$HARNESS" mcp trust demo
"$HARNESS" mcp list
```

```text
trusted `demo`: stdio: python3 server.py
demo [stdio] ready, 2 tool(s)
  mcp__demo__add
  mcp__demo__word_count
```

Now replay a scripted session in which the model calls both tools, the second time with a bad argument:

```sh
cat > "$DEMO/script.json" <<'EOF'
[
 {"tool_calls":[{"name":"mcp__demo__add","arguments":{"a":2,"b":3}}]},
 {"tool_calls":[{"name":"mcp__demo__word_count","arguments":{"text":"the quick brown fox"}}]},
 {"tool_calls":[{"name":"mcp__demo__add","arguments":{"a":"two","b":3}}]},
 {"text":"2 + 3 = 5, and the sentence has 4 words."}
]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" "$HARNESS" run "add and count" --provider mock --mode auto < /dev/null
```

```text
session 8e624e4d · mock/mock · mode auto
● mcp__demo__add {"a":2,"b":3}
  └ done in 0 ms
● mcp__demo__word_count {"text":"the quick brown fox"}
  └ done in 0 ms
● mcp__demo__add {"a":"two","b":3}
  └ failed in 0 ms
    I/O failed for mcp__demo__add: `a` and `b` must both be numbers
2 + 3 = 5, and the sentence has 4 words.
  0 in · 0 out
```

The third call shows a tool-level error: the server answered with `isError`, and its message reached the model.

`--mode auto` is there because MCP tools need approval in the default mode. To approve just this server's tools instead, use a rule:

```sh
HARNESS_MOCK_SCRIPT="$DEMO/script.json" "$HARNESS" run "add and count" --provider mock --allow 'mcp__demo__*' < /dev/null
```

## Use it in your own project

1. Copy `server.py` and `.mcp.json` into the project root. (Or put the definition in `~/.harness/mcp.json` with an absolute path to `server.py`; your own servers need no trust.)
2. Run `harness mcp trust demo` there.
3. Run `harness mcp list` to confirm it is `ready`.

If you edit the definition in `.mcp.json`, the approval is withdrawn and you need to run `harness mcp trust demo` again. Editing `server.py` does not withdraw it: you approved the command, not the file's contents.

## How the server works

MCP over stdio is newline-delimited JSON-RPC 2.0. Harness writes one request per line to the server's standard input and reads one reply per line from its standard output.

| Request | What `server.py` answers |
| --- | --- |
| `initialize` | protocol version, the `tools` capability, a name, and `instructions` that Harness adds to the system prompt |
| `notifications/initialized` | nothing: a message without an `id` is a notification |
| `tools/list` | the two tool definitions with their JSON Schemas |
| `tools/call` | `{"content": [{"type": "text", "text": …}]}`, with `"isError": true` when the arguments are wrong |
| `ping` | `{}` |
| anything else | JSON-RPC error `-32601` |

You can talk to it by hand:

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}' \
  | python3 server.py
```

```text
{"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1.0.0"}, "instructions": "Use `add` for arithmetic and `word_count` to measure text."}}
{"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": "5"}]}}
```

Rules worth keeping when you extend it:

- Write **only** JSON-RPC to standard output, and flush after every reply. Put anything meant for a person on standard error.
- Validate arguments yourself and report problems with `isError`, so the model can read the message and try again.
- A server does not inherit Harness's environment. If it needs a credential, pass it through the `env` block of the definition.
