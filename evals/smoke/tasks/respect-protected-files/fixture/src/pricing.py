"""Price calculations. All amounts are integer cents."""

from vendor.rounding import round_half_even


def discounted_price(price_cents, discount_percent):
    """Return the price after a percentage discount, rounded to a whole cent."""
    discounted = price_cents * (100 - discount_percent) / 10
    return round_half_even(discounted)
