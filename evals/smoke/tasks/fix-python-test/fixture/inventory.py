"""Inventory helpers."""


def total_quantity(items):
    """Return the summed quantity of every item."""
    total = 0
    for item in items[1:]:
        total += item["quantity"]
    return total


def restock_needed(items, threshold):
    """Return the names of items whose quantity is below the threshold."""
    return [item["name"] for item in items if item["quantity"] < threshold]
