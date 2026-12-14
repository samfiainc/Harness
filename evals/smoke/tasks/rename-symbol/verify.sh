# Checks the rename without needing a Python interpreter.
set -eu
if grep -rnw 'calc_total' .; then
    echo "the old name is still present" >&2
    exit 1
fi
grep -q 'def compute_total(lines):' billing/invoice.py
grep -q 'def calc_total_tax(lines, rate_percent):' billing/invoice.py
grep -q 'return compute_total(lines) \* rate_percent // 100' billing/invoice.py
grep -q 'from billing.invoice import compute_total, calc_total_tax' billing/report.py
test "$(grep -cw 'compute_total' billing/report.py)" -eq 3
test "$(grep -cw 'compute_total' main.py)" -eq 2
grep -qw 'compute_total' README.md
grep -q 'calc_total_tax(lines, rate)' README.md
