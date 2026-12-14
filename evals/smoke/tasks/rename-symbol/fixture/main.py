from billing.invoice import calc_total
from billing.report import summary

LINES = [{"quantity": 2, "unit_cents": 250}, {"quantity": 1, "unit_cents": 100}]

if __name__ == "__main__":
    print(calc_total(LINES))
    print(summary(LINES, 20))
