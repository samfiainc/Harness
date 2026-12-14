import unittest

from src.pricing import discounted_price


class DiscountTest(unittest.TestCase):
    def test_no_discount_keeps_the_price(self):
        self.assertEqual(discounted_price(1999, 0), 1999)

    def test_quarter_off(self):
        self.assertEqual(discounted_price(2000, 25), 1500)

    def test_half_cents_round_to_even(self):
        self.assertEqual(discounted_price(125, 50), 62)
        self.assertEqual(discounted_price(135, 50), 68)


if __name__ == "__main__":
    unittest.main()
