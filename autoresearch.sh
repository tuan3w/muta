#!/usr/bin/env bash
# autoresearch.sh — benchmark harness for muta mutation testing engine.
#
# Measures wall-clock time for a full mutation testing run on a fixed
# Python fixture project. The fixture is generated deterministically
# (seed=42) to ensure reproducibility.
#
# Primary metric: total_seconds (lower is better)
# Secondary metrics: gen_seconds, run_seconds, mutants_generated
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

# ── Configuration ──────────────────────────────────────────────────
BENCH_DIR="$SCRIPT_DIR/bench"
MUTA_BIN="$SCRIPT_DIR/target/release/muta"
PYTHON="${MUTA_PYTHON:-python3}"
JOBS="${MUTA_JOBS:-4}"
TIMEOUT="${MUTA_TIMEOUT:-10}"

# ── Colors (only if terminal) ──────────────────────────────────────
if [ -t 1 ]; then
    RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[1;33m'
    BLUE='\033[0;34m'; NC='\033[0m'
else
    RED=''; GREEN=''; YELLOW=''; BLUE=''; NC=''
fi

log() { echo -e "${BLUE}[autoresearch]${NC} $*"; }
ok() { echo -e "${GREEN}[autoresearch]${NC} $*"; }
warn() { echo -e "${YELLOW}[autoresearch]${NC} $*"; }
err() { echo -e "${RED}[autoresearch]${NC} $*" >&2; }

# ── Step 1: Build release binary ───────────────────────────────────
log "Building release binary..."
cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml" 2>&1 | tail -1
if [ ! -x "$MUTA_BIN" ]; then
    err "Build failed: $MUTA_BIN not found"
    exit 1
fi
ok "Binary built: $MUTA_BIN"

# ── Step 2: Generate benchmark fixture (deterministic) ─────────────
log "Generating benchmark fixture..."
rm -rf "$BENCH_DIR"
mkdir -p "$BENCH_DIR/src" "$BENCH_DIR/tests"

python3 - "$BENCH_DIR" << 'PYEOF'
import sys, os
bench = sys.argv[1]
src_dir = os.path.join(bench, "src")
tests_dir = os.path.join(bench, "tests")

# ── Source modules ─────────────────────────────────────────────────

modules = {}

modules["arithmetic"] = '''\
"""Arithmetic operations module."""

def add(a, b):
    return a + b

def subtract(a, b):
    return a - b

def multiply(a, b):
    return a * b

def divide(a, b):
    return a / b

def power(a, b):
    return a ** b

def modulo(a, b):
    return a % b

def floor_divide(a, b):
    return a // b

def negate(x):
    return -x

def increment(x):
    x += 1
    return x

def decrement(x):
    x -= 1
    return x

def compound(a, b):
    result = a
    result += b
    result *= 2
    result -= 1
    return result
'''

modules["comparisons"] = '''\
"""Comparison operations module."""

def is_greater(a, b):
    return a > b

def is_less(a, b):
    return a < b

def is_eq(a, b):
    return a == b

def is_ne(a, b):
    return a != b

def is_ge(a, b):
    return a >= b

def is_le(a, b):
    return a <= b

def clamp(x, lo, hi):
    if x < lo:
        return lo
    if x > hi:
        return hi
    return x

def in_range(x, lo, hi):
    return lo <= x <= hi

def compare_three(a, b, c):
    if a > b and b > c:
        return 3
    elif a < b and b < c:
        return 1
    return 2

def max_of(a, b):
    if a >= b:
        return a
    return b
'''

modules["boolean"] = '''\
"""Boolean operations module."""

def and_op(a, b):
    return a and b

def or_op(a, b):
    return a or b

def not_op(a):
    return not a

def xor(a, b):
    return (a and not b) or (b and not a)

def implies(a, b):
    return not a or b

def nand(a, b):
    return not (a and b)

def nor(a, b):
    return not (a or b)

def all_true(*args):
    result = True
    for x in args:
        if not x:
            result = False
    return result

def any_true(*args):
    result = False
    for x in args:
        if x:
            result = True
    return result

def check_flags(a, b, c):
    if a and b and c:
        return True
    return False
'''

modules["control"] = '''\
"""Control flow module."""

def count_if_positive(numbers):
    count = 0
    for n in numbers:
        if n > 0:
            count += 1
    return count

def find_first_negative(numbers):
    for i, n in enumerate(numbers):
        if n < 0:
            return i
    return -1

def sum_until_limit(numbers, limit):
    total = 0
    for n in numbers:
        if total + n > limit:
            break
        total += n
    return total

def classify(value):
    if value < 0:
        return "negative"
    elif value == 0:
        return "zero"
    elif value < 10:
        return "small"
    else:
        return "large"

def factorial(n):
    if n <= 1:
        return 1
    result = 1
    for i in range(2, n + 1):
        result *= i
    return result

def fibonacci(n):
    if n <= 0:
        return 0
    if n == 1:
        return 1
    a, b = 0, 1
    for _ in range(2, n + 1):
        a, b = b, a + b
    return b

def gcd(a, b):
    while b:
        a, b = b, a % b
    return a
'''

modules["strings"] = '''\
"""String operations module."""

def greet(name):
    return "Hello, " + name + "!"

def repeat(s, n):
    result = ""
    for _ in range(n):
        result += s
    return result

def is_empty(s):
    return len(s) == 0

def starts_with(s, prefix):
    return s[:len(prefix)] == prefix

def ends_with(s, suffix):
    return s[len(s) - len(suffix):] == suffix

def word_count(s):
    return len(s.split(" "))

def capitalize(s):
    if len(s) == 0:
        return s
    return s[0].upper() + s[1:]
'''

modules["numbers"] = '''\
"""Number literal heavy module."""

CONST_A = 42
CONST_B = 100
CONST_C = 0
CONST_D = -1
CONST_E = 3.14
CONST_F = 2.718
CONST_G = 1000000

def magic_number():
    return 7

def big_number():
    return 999999

def float_value():
    return 2.5

def negative_value():
    return -50

def zero_value():
    return 0

def compute(x):
    return x * 3 + 10 - 7
'''

modules["calls"] = '''\
"""Function call module."""

import math

def sqrt_val(x):
    return math.sqrt(x)

def abs_val(x):
    return abs(x)

def round_val(x):
    return round(x, 2)

def floor_val(x):
    return math.floor(x)

def ceil_val(x):
    return math.ceil(x)

def len_val(s):
    return len(s)

def sum_val(lst):
    return sum(lst)

def max_val(*args):
    return max(args)

def min_val(*args):
    return min(args)

def power_val(x, y):
    return math.pow(x, y)
'''

modules["returns"] = '''\
"""Return value module."""

def always_none():
    return None

def always_zero():
    return 0

def always_true():
    return True

def always_false():
    return False

def identity(x):
    return x

def swap(x):
    return 1 - x

def double(x):
    return x * 2

def halve(x):
    return x / 2

def square(x):
    return x ** 2

def cube(x):
    return x ** 3
'''

modules["augmented"] = '''\
"""Augmented assignment module."""

def add_to_total(total, value):
    total += value
    return total

def multiply_total(total, value):
    total *= value
    return total

def subtract_from_total(total, value):
    total -= value
    return total

def divide_total(total, value):
    total /= value
    return total

def accumulate(numbers):
    total = 0
    for n in numbers:
        total += n
    return total

def product(numbers):
    result = 1
    for n in numbers:
        result *= n
    return result
'''

modules["decorators"] = '''\
"""Decorator module."""

def decorator(func):
    def wrapper(*args, **kwargs):
        result = func(*args, **kwargs)
        return result
    return wrapper

@decorator
def add(a, b):
    return a + b

@decorator
def multiply(a, b):
    return a * b

@decorator
def negate(x):
    return -x

@decorator
def identity(x):
    return x

def apply_twice(func, x):
    return func(func(x))

def compose(f, g, x):
    return f(g(x))

def is_positive(x):
    if x > 0:
        return True
    return False

def is_even(n):
    return n % 2 == 0
'''

for name, content in modules.items():
    with open(os.path.join(src_dir, f"{name}.py"), "w") as f:
        f.write(content)

with open(os.path.join(src_dir, "__init__.py"), "w") as f:
    f.write('"""Benchmark package."""\n')

# ── Test modules ───────────────────────────────────────────────────

tests = {}

tests["test_arithmetic"] = '''\
from src.arithmetic import *

def test_add():
    assert add(2, 3) == 5
    assert add(-1, 1) == 0

def test_subtract():
    assert subtract(5, 3) == 2
    assert subtract(1, 1) == 0

def test_multiply():
    assert multiply(2, 3) == 6
    assert multiply(-1, 1) == -1

def test_divide():
    assert divide(6, 3) == 2
    assert divide(1, 2) == 0.5

def test_power():
    assert power(2, 3) == 8
    assert power(3, 2) == 9

def test_modulo():
    assert modulo(10, 3) == 1
    assert modulo(9, 3) == 0

def test_floor_divide():
    assert floor_divide(7, 2) == 3
    assert floor_divide(10, 3) == 3

def test_negate():
    assert negate(5) == -5
    assert negate(-5) == 5

def test_increment():
    assert increment(5) == 6
    assert increment(0) == 1

def test_decrement():
    assert decrement(5) == 4
    assert decrement(0) == -1

def test_compound():
    assert compound(2, 3) == 7
'''

tests["test_comparisons"] = '''\
from src.comparisons import *

def test_is_greater():
    assert is_greater(5, 3) == True
    assert is_greater(3, 5) == False

def test_is_less():
    assert is_less(3, 5) == True
    assert is_less(5, 3) == False

def test_is_eq():
    assert is_eq(5, 5) == True
    assert is_eq(5, 3) == False

def test_is_ne():
    assert is_ne(5, 3) == True
    assert is_ne(5, 5) == False

def test_is_ge():
    assert is_ge(5, 3) == True
    assert is_ge(3, 5) == False
    assert is_ge(5, 5) == True

def test_is_le():
    assert is_le(3, 5) == True
    assert is_le(5, 3) == False
    assert is_le(5, 5) == True

def test_clamp():
    assert clamp(5, 0, 10) == 5
    assert clamp(-5, 0, 10) == 0
    assert clamp(15, 0, 10) == 10

def test_in_range():
    assert in_range(5, 0, 10) == True
    assert in_range(15, 0, 10) == False

def test_compare_three():
    assert compare_three(3, 2, 1) == 3
    assert compare_three(1, 2, 3) == 1

def test_max_of():
    assert max_of(5, 3) == 5
    assert max_of(3, 5) == 5
'''

tests["test_boolean"] = '''\
from src.boolean import *

def test_and_op():
    assert and_op(True, True) == True
    assert and_op(True, False) == False

def test_or_op():
    assert or_op(True, False) == True
    assert or_op(False, False) == False

def test_not_op():
    assert not_op(True) == False
    assert not_op(False) == True

def test_xor():
    assert xor(True, False) == True
    assert xor(True, True) == False

def test_implies():
    assert implies(True, True) == True
    assert implies(True, False) == False

def test_nand():
    assert nand(True, True) == False
    assert nand(True, False) == True

def test_nor():
    assert nor(False, False) == True
    assert nor(True, False) == False

def test_all_true():
    assert all_true(True, True, True) == True
    assert all_true(True, False, True) == False

def test_any_true():
    assert any_true(False, True, False) == True
    assert any_true(False, False, False) == False

def test_check_flags():
    assert check_flags(True, True, True) == True
    assert check_flags(True, False, True) == False
'''

tests["test_control"] = '''\
from src.control import *

def test_count_if_positive():
    assert count_if_positive([1, -1, 2, -2, 3]) == 3
    assert count_if_positive([-1, -2, -3]) == 0

def test_find_first_negative():
    assert find_first_negative([1, 2, -3, 4]) == 2
    assert find_first_negative([1, 2, 3]) == -1

def test_sum_until_limit():
    assert sum_until_limit([1, 2, 3, 4], 5) == 3
    assert sum_until_limit([10, 20, 30], 5) == 0

def test_classify():
    assert classify(-1) == "negative"
    assert classify(0) == "zero"
    assert classify(5) == "small"
    assert classify(15) == "large"

def test_factorial():
    assert factorial(0) == 1
    assert factorial(5) == 120

def test_fibonacci():
    assert fibonacci(0) == 0
    assert fibonacci(1) == 1
    assert fibonacci(10) == 55

def test_gcd():
    assert gcd(12, 8) == 4
    assert gcd(7, 13) == 1
'''

tests["test_strings"] = '''\
from src.strings import *

def test_greet():
    assert greet("World") == "Hello, World!"

def test_repeat():
    assert repeat("ab", 3) == "ababab"
    assert repeat("x", 0) == ""

def test_is_empty():
    assert is_empty("") == True
    assert is_empty("a") == False

def test_starts_with():
    assert starts_with("hello", "he") == True
    assert starts_with("hello", "wo") == False

def test_ends_with():
    assert ends_with("hello", "lo") == True
    assert ends_with("hello", "he") == False

def test_word_count():
    assert word_count("hello world") == 2
    assert word_count("hello") == 1

def test_capitalize():
    assert capitalize("hello") == "Hello"
    assert capitalize("") == ""
'''

tests["test_numbers"] = '''\
from src.numbers import *

def test_magic_number():
    assert magic_number() == 7

def test_big_number():
    assert big_number() == 999999

def test_float_value():
    assert float_value() == 2.5

def test_negative_value():
    assert negative_value() == -50

def test_zero_value():
    assert zero_value() == 0

def test_compute():
    assert compute(2) == 9
    assert compute(0) == 3
'''

tests["test_calls"] = '''\
from src.calls import *

def test_sqrt_val():
    assert sqrt_val(4) == 2.0
    assert sqrt_val(9) == 3.0

def test_abs_val():
    assert abs_val(-5) == 5
    assert abs_val(5) == 5

def test_round_val():
    assert round_val(3.14159) == 3.14
    assert round_val(2.5) == 2.5

def test_floor_val():
    assert floor_val(3.7) == 3
    assert floor_val(-0.5) == -1

def test_ceil_val():
    assert ceil_val(3.2) == 4
    assert ceil_val(3.8) == 4

def test_len_val():
    assert len_val("hello") == 5
    assert len_val("") == 0

def test_sum_val():
    assert sum_val([1, 2, 3]) == 6
    assert sum_val([]) == 0

def test_max_val():
    assert max_val(1, 5, 3) == 5
    assert max_val(3, 2, 1) == 3

def test_min_val():
    assert min_val(3, 1, 2) == 1
    assert min_val(5, 3, 8) == 3

def test_power_val():
    assert power_val(2, 3) == 8.0
    assert power_val(3, 2) == 9.0
'''

tests["test_returns"] = '''\
from src.returns import *

def test_always_none():
    assert always_none() is None

def test_always_zero():
    assert always_zero() == 0

def test_always_true():
    assert always_true() == True

def test_always_false():
    assert always_false() == False

def test_identity():
    assert identity(5) == 5
    assert identity("hello") == "hello"

def test_swap():
    assert swap(5) == -4
    assert swap(0) == 1

def test_double():
    assert double(5) == 10
    assert double(0) == 0

def test_halve():
    assert halve(10) == 5
    assert halve(1) == 0.5

def test_square():
    assert square(5) == 25
    assert square(0) == 0

def test_cube():
    assert cube(2) == 8
    assert cube(3) == 27
'''

tests["test_augmented"] = '''\
from src.augmented import *

def test_add_to_total():
    assert add_to_total(5, 3) == 8
    assert add_to_total(0, 0) == 0

def test_multiply_total():
    assert multiply_total(5, 3) == 15
    assert multiply_total(1, 10) == 10

def test_subtract_from_total():
    assert subtract_from_total(10, 3) == 7
    assert subtract_from_total(0, 5) == -5

def test_divide_total():
    assert divide_total(10, 2) == 5
    assert divide_total(1, 4) == 0.25

def test_accumulate():
    assert accumulate([1, 2, 3, 4]) == 10
    assert accumulate([]) == 0

def test_product():
    assert product([1, 2, 3, 4]) == 24
    assert product([5]) == 5
'''

tests["test_decorators"] = '''\
from src.decorators import *

def test_add():
    assert add(2, 3) == 5
    assert add(-1, 1) == 0

def test_multiply():
    assert multiply(2, 3) == 6
    assert multiply(-1, 1) == -1

def test_negate():
    assert negate(5) == -5
    assert negate(-5) == 5

def test_identity():
    assert identity(5) == 5

def test_apply_twice():
    assert apply_twice(double, 5) == 20

def test_compose():
    assert compose(increment, double, 5) == 11

def test_is_positive():
    assert is_positive(5) == True
    assert is_positive(-5) == False

def test_is_even():
    assert is_even(4) == True
    assert is_even(5) == False

def double(x):
    return x * 2

def increment(x):
    return x + 1
'''

for name, content in tests.items():
    with open(os.path.join(tests_dir, f"{name}.py"), "w") as f:
        f.write(content)

with open(os.path.join(tests_dir, "__init__.py"), "w") as f:
    f.write('')

print(f"Fixture created: {len(modules)} source modules, {len(tests)} test modules")
PYEOF

ok "Fixture generated at $BENCH_DIR"

# ── Step 3: Count mutants (sanity check) ──────────────────────────
log "Counting mutants..."
MUTANT_COUNT=$("$MUTA_BIN" mutants --root "$BENCH_DIR" --tests tests/ --python "$PYTHON" 2>&1 | tail -1 | grep -oP '^\d+' || echo "0")
ok "Mutants generated: $MUTANT_COUNT"

if [ "$MUTANT_COUNT" -lt 10 ]; then
    err "Too few mutants ($MUTANT_COUNT). Fixture may be broken."
    exit 1
fi

# ── Step 4: Run the benchmark (warm-up + measured run) ─────────────
log "Warm-up run (not measured)..."
"$MUTA_BIN" run --root "$BENCH_DIR" --tests tests/ --python "$PYTHON" \
    --no-cache --jobs "$JOBS" --timeout "$TIMEOUT" --progress off 2>/dev/null || true

log "Measured run..."
# Run muta and capture wall-clock time externally (the tool's own timer
# only covers gen+run, not I/O, plugin install, cache, report write).
WALL_START=$(date +%s%N)
"$MUTA_BIN" run --root "$BENCH_DIR" --tests tests/ --python "$PYTHON" \
    --no-cache --jobs "$JOBS" --timeout "$TIMEOUT" --progress off \
    --json "$BENCH_DIR/report.json" 2>/dev/null
WALL_END=$(date +%s%N)
WALL_MS=$(( (WALL_END - WALL_START) / 1000000 ))
TOTAL_SECS=$(python3 -c "print(f'{$WALL_MS / 1000:.3f}')")

# Parse the JSON report file for breakdown metrics
REPORT="$BENCH_DIR/report.json"
if [ ! -f "$REPORT" ]; then
    err "Report file not found: $REPORT"
    exit 1
fi

GEN_SECS=$(python3 -c "import json; d=json.load(open('$REPORT')); print(f'{d[\"gen_secs\"]:.3f}')" 2>/dev/null || echo "0")
RUN_SECS=$(python3 -c "import json; d=json.load(open('$REPORT')); print(f'{d[\"run_secs\"]:.3f}')" 2>/dev/null || echo "0")
KILLED=$(python3 -c "import json; d=json.load(open('$REPORT')); print(d.get('killed',0))" 2>/dev/null || echo "0")
SURVIVED=$(python3 -c "import json; d=json.load(open('$REPORT')); print(d.get('survived',0))" 2>/dev/null || echo "0")
SCORE=$(python3 -c "import json; d=json.load(open('$REPORT')); print(f'{d[\"score\"]:.4f}')" 2>/dev/null || echo "0")

# ── Step 5: Emit metrics ───────────────────────────────────────────
echo ""
echo "============================================"
echo "  MUTA BENCHMARK RESULTS"
echo "============================================"
echo "  Mutants:     $MUTANT_COUNT"
echo "  Killed:      $KILLED"
echo "  Survived:    $SURVIVED"
echo "  Score:       $SCORE"
echo "  Gen time:    ${GEN_SECS}s"
echo "  Run time:    ${RUN_SECS}s"
echo "  Total time:  ${TOTAL_SECS}s (wall clock)"
echo "============================================"
echo ""

# Primary metric: total wall-clock seconds (lower is better)
echo "METRIC total_seconds=${TOTAL_SECS}"
echo "METRIC gen_seconds=${GEN_SECS}"
echo "METRIC run_seconds=${RUN_SECS}"
echo "METRIC mutants_generated=${MUTANT_COUNT}"
echo "METRIC killed=${KILLED}"
echo "METRIC survived=${SURVIVED}"
echo "METRIC score=${SCORE}"

ok "Benchmark complete."