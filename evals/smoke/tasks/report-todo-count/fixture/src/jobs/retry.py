"""Retry scheduling."""


def next_delay(attempt):
    # TODO: add jitter
    return 2**attempt
