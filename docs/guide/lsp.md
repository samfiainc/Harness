# Language servers

With `--lsp`, Harness runs language servers for the workspace. That gives the model two things:

- **compiler errors right after an edit**, appended to the edit's result, so a mistake is caught in the same step instead of at the next build;
- **navigation by meaning**: definitions, references, types, outlines, and rename previews, instead of text search.

It is off by default. Turn it on with `--lsp` or `"lsp": true` in [`settings.json`](configuration.md). In a project's own settings file, `"lsp": true` counts only if you [trust the project](configuration.md#project-trust); otherwise it is ignored with a note.

The examples on this page are real output from `clangd` on a ten-line C file, driven through the binary with the scripted provider. `clangd` is the one built-in server that was installed on the machine used; the other built-in definitions come from the code and were not run. The project has not yet verified real servers beyond that; see [`crates/harness-lsp`](../../crates/harness-lsp/README.md).

> Language servers run project code: `rust-analyzer` runs build scripts and procedural macros, others load plugins. Enabling `--lsp` in a repository is a decision to trust it that far.

## Servers

Nothing is installed for you. A server is used when its program is on your `PATH`, and it is started the first time a file of its type is touched.

| Server | Program looked for | Files |
| --- | --- | --- |
| `rust-analyzer` | `rust-analyzer` | `rs` |
| `typescript-language-server` | `typescript-language-server --stdio` | `ts` `tsx` `mts` `cts` `js` `jsx` `mjs` `cjs` |
| `pyright` | `basedpyright-langserver --stdio`, else `pyright-langserver --stdio` | `py` `pyi` |
| `ruff` | `ruff server` | `py` `pyi` |
| `gopls` | `gopls` | `go` |
| `clangd` | `clangd --background-index` | `c` `h` `cc` `cpp` `cxx` `hh` `hpp` `hxx` `m` `mm` |
| `jdtls` | `jdtls` | `java` |
| `lua-language-server` | `lua-language-server` | `lua` |
| `zls` | `zls` | `zig` `zon` |
| `ruby-lsp` | `ruby-lsp` | `rb` `rake` `gemspec` `ru` |

Servers are chosen by file extension. A file with two servers (Python has `pyright` and `ruff`) gets diagnostics from both.

## Diagnostics after every edit

After a successful `write_file`, `edit_file`, `multi_edit`, `apply_patch`, or `move_file`, Harness waits up to three seconds for the language server's verdict on the edited files and appends any **new** errors to the tool result.

The scripted model changed `return a + b;` to `return a + c;`. The result it received:

```text
Edited main.c: 1 replacement at line 4 (+1 -1)
@@ -2,5 +2,5 @@
 
 int add(int a, int b) {
-    return a + b;
+    return a + c;
 }
 

LSP diagnostics: 1 new error after editing main.c
main.c:4:16 error [clang undeclared_var_use] Use of undeclared identifier 'c'
```

Things to know:

- Only errors are appended, and only ones that were not there before the edit. Warnings are available through `lsp_diagnostics`.
- If the server has not answered within three seconds (a large project still indexing, say), nothing is appended. The edit is never delayed longer and never fails because of the language server.
- At most eight files are checked after one multi-file patch.
- The summary is capped at 20 lines.

## Tools

`--lsp` adds six tools. All are read tools: they need no approval and work in `plan` mode. Lines and columns are 1-based. A position can be given as `line` and `column`, or as a `symbol` name with an optional `line` hint.

### `lsp_symbols`

Outline of a file (`path`), or a search across the workspace (`query`).

```text
$ lsp_symbols {"path": "main.c"}
    2 symbols in main.c:
    function add int (int, int)  :3:5
    function main int (void)  :7:5
```

### `lsp_definition`

Where a symbol is defined. `kind` may be `definition` (default), `type_definition`, or `implementation`.

```text
$ lsp_definition {"line": 8, "path": "main.c", "symbol": "add"}
    main.c:3:5  int add(int a, int b) {
```

### `lsp_references`

Every use of a symbol.

```text
$ lsp_references {"column": 5, "line": 3, "path": "main.c"}
    2 references of main.c:3:5:
    main.c:3:5  int add(int a, int b) {
    main.c:8:20  printf("%d\n", add(2, 3));
```

### `lsp_hover`

Signature and documentation.

```text
$ lsp_hover {"path": "main.c", "symbol": "add"}
    ### function `add`  
    
    ---
    → `int`  
    Parameters:  
    - `int a`
    - `int b`
    
    ---
    ```cpp
    int add(int a, int b)
    ```
```

### `lsp_rename`

A **preview** of a rename. It never changes files; the model applies the edits itself with the edit tools, under the usual permissions.

```text
$ lsp_rename {"new_name": "sum", "path": "main.c", "symbol": "add"}
    Rename preview (no files were changed): 2 edits in 1 file
    main.c
      3:5-3:8 `add` -> `sum`
      8:20-8:23 `add` -> `sum`
```

### `lsp_diagnostics`

With a `path`, checks that file now. Without one, reports what the running servers already know. `severity` (`error`, `warning`, `info`, `hint`; default `warning`) sets the least severe level to include.

```text
$ lsp_diagnostics {"path": "main.c"}
    No diagnostics for main.c.
```

and after the bad edit above, with no path:

```text
$ lsp_diagnostics {}
    1 diagnostic for the workspace (1 error, 0 warnings):
    main.c:4:16 error [clang undeclared_var_use] Use of undeclared identifier 'c'
    note: only files a language server has already analysed are covered; pass a file path to check that file now
```

## When a server is missing or broken

A language server that is absent, crashing, or still starting is not treated as a failed tool call. The tool answers with the reason and tells the model to fall back to text search, and the session carries on.

No server for the file type:

```text
$ lsp_symbols {"path": "notes.txt"}
    lsp_symbols could not get an answer from a language server: no language server is configured for .txt files. Use text search for this lookup instead.
```

A server that is on `PATH` but does not work. Here `rust-analyzer` was a `rustup` shim for a component that was not installed:

```text
$ lsp_symbols {"path": "lib.rs"}
    lsp_symbols could not get an answer from a language server: rust-analyzer failed to initialize: LSP transport stopped: LSP server closed stdout; stderr: error: Unknown binary 'rust-analyzer' in official toolchain 'stable-aarch64-apple-darwin'. (restarting in 0.5s). Use text search for this lookup instead.
```

The same failure also appears once in Harness's own log on standard error:

```text
WARN language server failed to start server=rust-analyzer error=rust-analyzer failed to initialize: …
```

A crashed server is restarted on next use with a growing delay, and disabled for the session after three consecutive failures.

Without `--lsp` the tools do not exist: `unknown tool: lsp_symbols`.

## Project configuration: `.harness/lsp.json`

A project can adjust or add servers:

```json
{
  "servers": {
    "ruff": { "disabled": true },
    "rust-analyzer": {
      "initialization_options": { "check": { "command": "clippy" } },
      "env": { "RA_LOG": "error" }
    },
    "nil": {
      "command": ["nil"],
      "extensions": ["nix"],
      "root_markers": ["flake.nix"]
    }
  }
}
```

An entry with the name of a built-in server overrides it; a new name defines a new server and needs `command` and `extensions`. Fields: `disabled`, `command`, `extensions`, `language_id`, `root_markers`, `root_strategy` (`nearest` or `outermost`), `initialization_options`, `settings`, `env`. A top-level `"disabled": true` turns every server off.

This file names programs to run, so it is honoured **only for [trusted projects](configuration.md#project-trust)**. In an untrusted project it is ignored without a message and the built-in definitions are used. Shown with a file that disables `clangd`:

| Project | `lsp_symbols` on `main.c` |
| --- | --- |
| untrusted | `2 symbols in main.c: …` (the file was ignored) |
| trusted | `no language server is configured for .c files` |

There is no user-level `lsp.json`. To change a server definition, the project must carry the file and you must trust the project.

Unknown fields are errors. In a trusted project, an invalid file turns the whole feature off for the session, with a message, and the `lsp_*` tools are not offered:

```text
lsp: language servers are unavailable: /tmp/demo/ws/.harness/lsp.json: invalid LSP configuration: unknown field `disabld`, expected …
```

## Limits

- Language servers are not confined by the [sandbox](sandbox.md).
- At most six servers run at once; the least recently used is shut down to make room.
- Only UTF-8 files up to 2 MiB inside the workspace are sent to a server.
- Servers are matched by extension only, so files such as `Gemfile` or `Dockerfile` get none.
- Renames and code actions are never applied by the language-server layer; `lsp_rename` is a preview.
- A server learns about a change when Harness touches the file. Changes made by shell commands (a code generator, `git checkout`) are picked up the next time an edit or an `lsp_*` call touches that file.
- The first lookup after start can be slow or empty while a server indexes. `lsp_diagnostics` with a path waits for that file; workspace-wide queries report only what is already known.
