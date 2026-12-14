"""A first-in, first-out job queue."""

_JOBS = []


def push(job):
    # TODO: reject duplicate jobs
    _JOBS.append(job)


def pop():
    # TODO: block when the queue is empty
    return _JOBS.pop(0)
