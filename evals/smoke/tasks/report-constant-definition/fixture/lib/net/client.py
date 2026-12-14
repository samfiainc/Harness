from lib.net.policy import DEFAULT_RETRY_LIMIT, DEFAULT_TIMEOUT_SECONDS


def fetch(url, retries=DEFAULT_RETRY_LIMIT):
    """Pretend to fetch a URL."""
    return f"GET {url} retries={retries} timeout={DEFAULT_TIMEOUT_SECONDS}"
