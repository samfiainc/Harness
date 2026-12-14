#!/usr/bin/env python3
"""PostToolUse hook: format the files an edit touched.

Runs the formatter for each edited file's type, if that formatter is
installed. When formatting changed a file, says so in `additionalContext`,
which is appended to the tool result so the model knows the text on disk is
no longer exactly what it wrote. Never blocks: a missing or failing formatter
is reported and the run carries on.
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys

# extension -> command; the file path is appended. Edit for your project.
FORMATTERS = {
    ".rs": ["rustfmt", "--edition", "2021"],
    ".py": ["ruff", "format", "--quiet"],
    ".go": ["gofmt", "-w"],
    ".js": ["prettier", "--write", "--log-level", "warn"],
    ".ts": ["prettier", "--write", "--log-level", "warn"],
    ".json": ["prettier", "--write", "--log-level", "warn"],
}

PATCH_HEADERS = ("*** Add File: ", "*** Update File: ", "*** Move to: ")


def edited_paths(tool_input):
    if not isinstance(tool_input, dict):
        return []
    paths = [tool_input.get(key) for key in ("path", "file_path", "destination")]
    patch = tool_input.get("patch")
    if isinstance(patch, str):
        for line in patch.splitlines():
            for header in PATCH_HEADERS:
                if line.startswith(header):
                    paths.append(line[len(header):].strip())
    seen = []
    for path in paths:
        if isinstance(path, str) and path and path not in seen:
            seen.append(path)
    return seen


def digest(path):
    with open(path, "rb") as handle:
        return hashlib.sha256(handle.read()).hexdigest()


def main():
    payload = json.load(sys.stdin)
    response = payload.get("tool_response") or {}
    if response.get("is_error"):
        return 0  # the edit did not happen
    root = os.path.realpath(payload.get("project_dir") or os.getcwd())
    notes = []
    for relative in edited_paths(payload.get("tool_input")):
        path = os.path.realpath(os.path.join(root, relative))
        # Only ever touch regular files inside the project.
        if not path.startswith(root + os.sep) or not os.path.isfile(path):
            continue
        command = FORMATTERS.get(os.path.splitext(path)[1])
        if not command or not shutil.which(command[0]):
            continue
        before = digest(path)
        result = subprocess.run(command + [path], capture_output=True, text=True, timeout=20)
        if result.returncode != 0:
            detail = (result.stderr or result.stdout).strip().splitlines()[-5:]
            notes.append(f"{command[0]} could not format {relative}:\n" + "\n".join(detail))
        elif digest(path) != before:
            notes.append(f"{relative} was reformatted by {command[0]}; re-read it before editing it again.")
    if notes:
        print(json.dumps({"additionalContext": "\n".join(notes)}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
