from lib.net.client import fetch
from lib.net.policy import DEFAULT_RETRY_LIMIT

print(fetch("https://example.invalid", DEFAULT_RETRY_LIMIT))
