"""String helpers."""


def shorten(text, limit):
    """Cut text to at most limit characters, marking the cut with an ellipsis."""
    return text if len(text) <= limit else text[: limit - 1] + "\u2026"


def capitalize_first(text):
    return text[:1].upper() + text[1:]
