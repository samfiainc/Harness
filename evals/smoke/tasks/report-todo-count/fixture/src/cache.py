"""A tiny in-memory cache."""

_STORE = {}


def get(key):
    # TODO: expire entries after a time limit
    return _STORE.get(key)


def put(key, value):
    # TODO: bound the cache size
    _STORE[key] = value
