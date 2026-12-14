"""Blog posts."""

import re


def slugify(text):
    """Lower-case text and join its alphanumeric runs with single hyphens."""
    return "-".join(re.findall(r"[a-z0-9]+", text.lower()))


def post_url(title):
    return f"/posts/{slugify(title)}"
