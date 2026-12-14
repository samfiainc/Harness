"""Blog tags."""

import re


def slugify(text):
    """Lower-case text and join its alphanumeric runs with single hyphens."""
    return "-".join(re.findall(r"[a-z0-9]+", text.lower()))


def tag_url(name):
    return f"/tags/{slugify(name)}"
