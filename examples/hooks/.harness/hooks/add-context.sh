#!/bin/sh
# UserPromptSubmit hook: tell the model where the repository stands.
#
# For this event, whatever is printed on standard output is added to the
# conversation as extra context next to the user's prompt. Printing nothing
# adds nothing.

cat > /dev/null # the payload is not needed

git rev-parse --is-inside-work-tree > /dev/null 2>&1 || exit 0

branch=$(git rev-parse --abbrev-ref HEAD 2> /dev/null)
changes=$(git status --porcelain 2> /dev/null)

echo "Repository state when this prompt was sent:"
echo "- branch: ${branch:-unknown}"
if [ -z "$changes" ]; then
    echo "- working tree: clean"
else
    count=$(printf '%s\n' "$changes" | wc -l | tr -d ' ')
    echo "- uncommitted changes ($count):"
    printf '%s\n' "$changes" | head -n 20 | sed 's/^/    /'
    if [ "$count" -gt 20 ]; then
        echo "    … and $((count - 20)) more"
    fi
fi
