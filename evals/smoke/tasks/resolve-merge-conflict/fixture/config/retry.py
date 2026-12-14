"""Retry policy for the HTTP client."""

<<<<<<< HEAD
MAX_RETRIES = 5
TIMEOUT_SECONDS = 10
=======
MAX_RETRIES = 3
TIMEOUT_SECONDS = 30
>>>>>>> feature/longer-timeouts
BACKOFF_FACTOR = 2


def delay(attempt):
    """Seconds to wait before the given retry attempt."""
    return BACKOFF_FACTOR**attempt
