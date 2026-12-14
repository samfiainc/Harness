"""Plain-text invoice reports."""

from billing.invoice import calc_total, calc_total_tax


def summary(lines, rate_percent):
    total = calc_total(lines)
    tax = calc_total_tax(lines, rate_percent)
    return f"total={total} tax={tax} due={total + tax}"


def is_empty(lines):
    return calc_total(lines) == 0
