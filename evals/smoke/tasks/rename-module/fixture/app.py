from utils.strings import shorten
from utils import strings


def headline(raw):
    return strings.capitalize_first(shorten(raw, 40))
