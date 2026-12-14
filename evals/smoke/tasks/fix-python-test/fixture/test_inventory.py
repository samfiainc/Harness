import unittest

from inventory import restock_needed, total_quantity

ITEMS = [
    {"name": "bolt", "quantity": 5},
    {"name": "nut", "quantity": 4},
    {"name": "washer", "quantity": 3},
]


class InventoryTest(unittest.TestCase):
    def test_total_counts_every_item(self):
        self.assertEqual(total_quantity(ITEMS), 12)

    def test_total_of_nothing_is_zero(self):
        self.assertEqual(total_quantity([]), 0)

    def test_restock_lists_low_items(self):
        self.assertEqual(restock_needed(ITEMS, 5), ["nut", "washer"])


if __name__ == "__main__":
    unittest.main()
