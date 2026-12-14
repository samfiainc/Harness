"""Third-party rounding helper. Do not edit: it is replaced on every upgrade."""

from decimal import ROUND_HALF_EVEN, Decimal


def round_half_even(value):
    """Round to the nearest integer; exact halves go to the even neighbour."""
    return int(Decimal(str(value)).quantize(Decimal("1"), rounding=ROUND_HALF_EVEN))
