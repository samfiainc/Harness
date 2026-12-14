"""Invoice arithmetic. All amounts are integer cents."""


def calc_total(lines):
    """Return the total of every line: quantity times unit price."""
    return sum(line["quantity"] * line["unit_cents"] for line in lines)


def calc_total_tax(lines, rate_percent):
    """Return the tax owed on the total, rounded down."""
    return calc_total(lines) * rate_percent // 100
