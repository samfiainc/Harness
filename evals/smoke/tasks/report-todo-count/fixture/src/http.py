"""HTTP helpers."""


def build_url(host, path):
    # TODO: validate the host
    # TODO: percent-encode the path
    return f"https://{host}/{path}"


def parse_status(line):
    # Done: handles HTTP/1.1 and HTTP/2 status lines.
    return int(line.split()[1])
