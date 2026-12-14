#!/usr/bin/env python3
"""PreToolUse hook: refuse edits to protected paths.

Reads the hook payload on standard input. Exits 2 with a message on standard
error to block the call; the message is given to the model as the reason.
Exits 0 to let the call continue to the normal permission check.
"""
import fnmatch
import json
import posixpath
import sys

# Shell-style patterns, matched against the workspace-relative path and
# against the file name alone. Edit this list for your project.
PROTECTED = [
    ".env",
    "*.env",
    "*.pem",
    "secrets/*",
    "migrations/*",
    ".harness/hooks.json",
    ".harness/hooks/*",
]

# Headers that name a file inside an apply_patch payload.
PATCH_HEADERS = ("*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: ")


def targets(tool_input):
    """Every path the call would create, change, move, or delete."""
    if not isinstance(tool_input, dict):
        return []
    paths = [tool_input.get(key) for key in ("path", "file_path", "source", "destination")]
    patch = tool_input.get("patch")
    if isinstance(patch, str):
        for line in patch.splitlines():
            for header in PATCH_HEADERS:
                if line.startswith(header):
                    paths.append(line[len(header):].strip())
    return [path for path in paths if isinstance(path, str) and path]


def is_protected(path):
    # Compare the path the tool will resolve, not the spelling the model chose:
    # "./secrets/a" and "x/../secrets/a" are both "secrets/a".
    normal = posixpath.normpath(path.replace("\\", "/"))
    name = posixpath.basename(normal)
    return any(
        fnmatch.fnmatchcase(normal, pattern) or fnmatch.fnmatchcase(name, pattern)
        for pattern in PROTECTED
    )


def main():
    try:
        payload = json.load(sys.stdin)
    except ValueError as error:
        # Fail closed: an unreadable payload must not wave an edit through.
        print(f"protect-paths: could not read the hook payload: {error}", file=sys.stderr)
        return 2
    blocked = sorted({path for path in targets(payload.get("tool_input")) if is_protected(path)})
    if blocked:
        print(
            f"{', '.join(blocked)} is protected in this project and must not be changed by the "
            "agent. Leave it as it is and tell the user what change is needed.",
            file=sys.stderr,
        )
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
