//! Numbers as text and text as numbers: `Number::toString` in radix 10,
//! `toFixed`, `toExponential` and `toPrecision` on the exact value of the
//! double, and `Number("...")`, `parseInt` and `parseFloat`.
//!
//! A double's exact decimal expansion is finite, and never longer than
//! 767 digits before the point and 1074 after it, so every fixed-precision
//! format here works on that expansion (`exact_digits`) instead of on
//! rounded intermediate values.

/// `Number::toString()`: the shortest digits that read back as the same
/// double, laid out as a script writes them.
pub fn fmt_num(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    // -0 as well
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let (digits, e) = shortest_digits(n.abs());
    let s = layout(&digits, e);
    if n < 0.0 {
        format!("-{s}")
    } else {
        s
    }
}

/// The significant digits of `x` (finite, positive): no dot, and no
/// leading or trailing zeros. `e` is such that `x` is `0.<digits>` times
/// `10^e`.
fn shortest_digits(x: f64) -> (String, i32) {
    // Rust's exponent form is the shortest digits that round-trip
    let s = format!("{x:e}");
    let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    (digits.to_string(), exp.parse::<i32>().unwrap_or(0) + 1)
}

/// Number::toString's layout: `digits` are `k` significant digits of a
/// number that is `0.<digits>` times `10^e`.
fn layout(digits: &str, e: i32) -> String {
    let k = digits.len() as i32;
    // in exponent form only from 1e21 up, and below 1e-6
    if e > 21 || e <= -6 {
        // exponent notation
        let exp = e - 1;
        let sign = if exp < 0 { '-' } else { '+' };
        let head = &digits[..1];
        return if k == 1 {
            format!("{head}e{sign}{}", exp.abs())
        } else {
            format!("{head}.{}e{sign}{}", &digits[1..], exp.abs())
        };
    }
    // e is in (-6, 21]
    if e <= 0 {
        return format!("0.{}{digits}", "0".repeat((-e) as usize));
    }
    let split = e as usize;
    if split >= digits.len() {
        return format!("{digits}{}", "0".repeat(split - digits.len()));
    }
    format!("{}.{}", &digits[..split], &digits[split..])
}

/// `Number.prototype.toString(radix)` for radix 2 to 36.
pub(crate) fn to_string_radix(n: f64, radix: u32) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let (sign, x) = if n < 0.0 { ("-", n.abs()) } else { ("", n) };
    let (big, k) = exact_digits(x);
    let d = big.to_radix(10);
    let (int, frac) = if k == 0 {
        (d.as_str(), "")
    } else if k >= d.len() {
        ("0", d.as_str())
    } else {
        d.split_at(d.len() - k)
    };
    let mut out = String::new();
    if !int.is_empty() {
        let mut whole = Big::default();
        for chunk in int.as_bytes().chunks(9) {
            if !whole.is_zero() {
                whole.mul_small(1_000_000_000);
            }
            let v: u32 = std::str::from_utf8(chunk).unwrap().parse().unwrap();
            whole.add_small(v);
        }
        out.push_str(&whole.to_radix(radix));
    } else {
        out.push('0');
    }
    if !frac.is_empty() && frac.bytes().any(|b| b != b'0') {
        out.push('.');
        // The fraction is `frac / 10^k`. Each step scales it by the radix:
        // what overflows `k` digits is the next digit. (Simplest form: a
        // fraction that does not terminate in this radix is cut off after
        // as many digits as any double can need, rather than shortened to
        // the fewest that still read back exactly.)
        let mut f: Vec<u8> = frac.bytes().map(|b| b - b'0').collect();
        let limit = (1100.0 / f64::from(radix).log2()) as usize + 2;
        let mut count = 0;
        while count < limit && f.iter().any(|&d| d != 0) {
            let mut carry = 0u32;
            for d in f.iter_mut().rev() {
                let v = u32::from(*d) * radix + carry;
                *d = (v % 10) as u8;
                carry = v / 10;
            }
            out.push(digit_char(carry));
            count += 1;
        }
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            out.pop();
        }
    }
    format!("{sign}{out}")
}

fn digit_char(d: u32) -> char {
    match d {
        0..=9 => (b'0' + d as u8) as char,
        _ => (b'a' + (d - 10) as u8) as char,
    }
}

// ---------------------------------------------------------------- big

/// A non-negative integer of any size, in base 2^32.
#[derive(Default)]
struct Big(Vec<u32>);

impl Big {
    fn from_u64(v: u64) -> Big {
        let mut b = Big(vec![v as u32, (v >> 32) as u32]);
        b.trim();
        b
    }

    fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    fn trim(&mut self) {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
    }

    fn mul_small(&mut self, m: u32) {
        let mut carry = 0u64;
        for limb in &mut self.0 {
            let p = u64::from(*limb) * u64::from(m) + carry;
            *limb = p as u32;
            carry = p >> 32;
        }
        if carry > 0 {
            self.0.push(carry as u32);
        }
    }

    /// Multiply by `2^bits`.
    fn shl(&mut self, bits: usize) {
        let mut left = bits;
        while left > 0 {
            let step = left.min(29);
            self.mul_small(1 << step);
            left -= step;
        }
    }

    fn add_small(&mut self, a: u32) {
        let mut carry = u64::from(a);
        for limb in &mut self.0 {
            let s = u64::from(*limb) + carry;
            *limb = s as u32;
            carry = s >> 32;
            if carry == 0 {
                return;
            }
        }
        if carry > 0 {
            self.0.push(carry as u32);
        }
    }

    /// Divide by `d` (non-zero), giving the remainder.
    fn div_rem_small(&mut self, d: u32) -> u32 {
        let mut rem = 0u64;
        for limb in self.0.iter_mut().rev() {
            let cur = (rem << 32) | u64::from(*limb);
            *limb = (cur / u64::from(d)) as u32;
            rem = cur % u64::from(d);
        }
        self.trim();
        rem as u32
    }

    /// The number in base `radix` (2 to 36).
    fn to_radix(&self, radix: u32) -> String {
        let mut b = Big(self.0.clone());
        if b.is_zero() {
            return "0".to_string();
        }
        // several digits come out of each division
        let (mut chunk, mut per) = (1u32, 0usize);
        while let Some(next) = chunk.checked_mul(radix) {
            chunk = next;
            per += 1;
        }
        let mut out: Vec<u8> = Vec::new();
        while !b.is_zero() {
            let mut r = u64::from(b.div_rem_small(chunk));
            let places = if b.is_zero() {
                // the top group has no fixed width
                usize::MAX
            } else {
                per
            };
            let mut i = 0;
            while r > 0 && i < places {
                out.push(digit_char((r % u64::from(radix)) as u32) as u8);
                r /= u64::from(radix);
                i += 1;
            }
        }
        out.reverse();
        String::from_utf8(out).unwrap_or_default()
    }
}

/// The exact decimal expansion of `x` (finite, positive): `x` is
/// `big / 10^k`.
fn exact_digits(x: f64) -> (Big, usize) {
    let bits = x.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (m, e) = if biased == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), biased - 1075)
    };
    let mut n = Big::from_u64(m);
    if e >= 0 {
        n.shl(e as usize);
        return (n, 0);
    }
    // m / 2^k is m * 5^k / 10^k
    let k = (-e) as usize;
    let mut left = k;
    while left > 0 {
        let step = left.min(13);
        n.mul_small(5u32.pow(step as u32));
        left -= step;
    }
    (n, k)
}

/// `digits / 10^cut` where `cut` is not negative: rounded half up (a tie
/// goes to the larger value), without leading zeros.
fn round_cut(digits: &str, cut: usize) -> String {
    if cut == 0 {
        return plain(digits);
    }
    let padded = if digits.len() <= cut {
        format!("{:0>width$}", digits, width = cut + 1)
    } else {
        digits.to_string()
    };
    let (keep, rest) = padded.split_at(padded.len() - cut);
    if rest.as_bytes()[0] < b'5' {
        return plain(keep);
    }
    // one more, carrying through the kept digits
    let mut d: Vec<u8> = keep.as_bytes().to_vec();
    let mut i = d.len();
    loop {
        if i == 0 {
            d.insert(0, b'1');
            break;
        }
        i -= 1;
        if d[i] == b'9' {
            d[i] = b'0';
        } else {
            d[i] += 1;
            break;
        }
    }
    String::from_utf8(d).unwrap_or_default()
}

/// Digits without leading zeros ("0" for zero).
fn plain(digits: &str) -> String {
    let d = digits.trim_start_matches('0');
    if d.is_empty() {
        "0".to_string()
    } else {
        d.to_string()
    }
}

/// The digits rounded at `cut` places after the last kept one; a negative
/// `cut` pads with zeros instead.
fn rounded(digits: &str, cut: i64) -> String {
    if cut <= 0 {
        format!("{digits}{}", "0".repeat((-cut) as usize))
    } else {
        round_cut(digits, cut as usize)
    }
}

/// `sign`, the digits and a point `decimals` places from the right.
fn with_point(digits: &str, decimals: usize, negative: bool) -> String {
    let mut s = String::new();
    if negative {
        s.push('-');
    }
    if decimals == 0 {
        s.push_str(digits);
        return s;
    }
    if digits.len() <= decimals {
        s.push_str(&"0".repeat(decimals + 1 - digits.len()));
    }
    s.push_str(digits);
    s.insert(s.len() - decimals, '.');
    s
}

/// `Number.prototype.toFixed(f)`, for `f` from 0 to 100 and a finite `x`
/// below 10^21.
pub(crate) fn to_fixed(x: f64, f: usize) -> String {
    let negative = x < 0.0;
    if x == 0.0 {
        return with_point("0", f, false);
    }
    let (big, k) = exact_digits(x.abs());
    let d = big.to_radix(10);
    let digits = rounded(&d, k as i64 - f as i64);
    with_point(&digits, f, negative)
}

/// `Number.prototype.toExponential(f)`, for `f` from 0 to 100.
pub(crate) fn to_exponential(x: f64, f: usize) -> String {
    let negative = x < 0.0;
    let (digits, e) = if x == 0.0 {
        (format!("0{}", "0".repeat(f)), 0i64)
    } else {
        let (big, k) = exact_digits(x.abs());
        let d = big.to_radix(10);
        let e = d.len() as i64 - k as i64 - 1;
        let mut digits = rounded(&d, d.len() as i64 - 1 - f as i64);
        let mut e = e;
        if digits.len() == f + 2 {
            // rounding carried out of the last place: 9.99 -> 10.0
            e += 1;
            digits.truncate(f + 1);
        }
        (digits, e)
    };
    let sign = if e < 0 { '-' } else { '+' };
    let mut s = String::new();
    if negative {
        s.push('-');
    }
    s.push_str(&digits[..1]);
    if f > 0 {
        s.push('.');
        s.push_str(&digits[1..]);
    }
    format!("{s}e{sign}{}", e.abs())
}

/// `Number.prototype.toPrecision(p)`, for `p` from 1 to 100.
pub(crate) fn to_precision(x: f64, p: usize) -> String {
    if x == 0.0 {
        return with_point("0", p - 1, false);
    }
    let negative = x < 0.0;
    let (big, k) = exact_digits(x.abs());
    let d = big.to_radix(10);
    let mut e = d.len() as i64 - k as i64 - 1;
    let mut digits = rounded(&d, d.len() as i64 - p as i64);
    if digits.len() == p + 1 {
        e += 1;
        digits.truncate(p);
    }
    // fixed notation while the first digit is not far from the point
    if e >= -6 && e < p as i64 {
        if e >= 0 {
            return with_point(&digits, p - 1 - e as usize, negative);
        }
        let mut s = String::new();
        if negative {
            s.push('-');
        }
        s.push_str("0.");
        s.push_str(&"0".repeat((-e - 1) as usize));
        s.push_str(&digits);
        return s;
    }
    let sign = if e < 0 { '-' } else { '+' };
    let mut s = String::new();
    if negative {
        s.push('-');
    }
    s.push_str(&digits[..1]);
    if p > 1 {
        s.push('.');
        s.push_str(&digits[1..]);
    }
    format!("{s}e{sign}{}", e.abs())
}

// ---------------------------------------------------------------- text

/// A character the number readers skip: a space, a line terminator, or a BOM.
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}'
}

/// `ToNumber` of a string.
pub(crate) fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_space);
    if t.is_empty() {
        return 0.0;
    }
    for (prefix, radix) in [
        ("0x", 16u32),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return radix_value(rest, radix);
        }
    }
    let (sign, body) = match t.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    if !is_decimal(body) {
        return f64::NAN;
    }
    // validated above, so this reads neither "inf" nor "nan"
    body.parse::<f64>()
        .map(|v| sign * v)
        .unwrap_or(f64::NAN)
}

/// Whether `s` is a decimal literal: digits, one dot at most, an exponent.
fn is_decimal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == b.len()
}

/// The value of a run of digits in `radix`: exact up to 2^63, then
/// multiplied out in the double.
fn radix_value(s: &str, radix: u32) -> f64 {
    let (mut exact, mut value, mut any, mut overflowed) = (0u64, 0.0f64, false, false);
    for c in s.chars() {
        let Some(d) = c.to_digit(radix) else {
            return f64::NAN;
        };
        any = true;
        if !overflowed {
            match exact
                .checked_mul(u64::from(radix))
                .and_then(|v| v.checked_add(u64::from(d)))
            {
                Some(v) => exact = v,
                None => {
                    overflowed = true;
                    value = exact as f64;
                }
            }
        }
        if overflowed {
            value = value * f64::from(radix) + f64::from(d);
        }
    }
    if !any {
        f64::NAN
    } else if overflowed {
        value
    } else {
        exact as f64
    }
}

/// `parseInt(string, radix)`: leading whitespace and sign, a `0x`/`0o`/`0b`
/// prefix when the radix allows it, then the longest run of digits valid in
/// that radix (2-36). A radix of 0 means 10, or 16 for a `0x` prefix.
pub(crate) fn parse_int(s: &str, radix: i32) -> f64 {
    let cs = s.trim_start_matches(is_js_space);
    let b = cs.as_bytes();
    let mut i = 0;
    let mut sign = 1.0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        if b[i] == b'-' {
            sign = -1.0;
        }
        i += 1;
    }
    let mut radix = radix;
    if b.get(i) == Some(&b'0') {
        let prefix = match b.get(i + 1).map(|c| c.to_ascii_lowercase()) {
            Some(b'x') => Some(16),
            Some(b'o') => Some(8),
            Some(b'b') => Some(2),
            _ => None,
        };
        // the prefix applies when the radix is unset or agrees with it
        if let Some(pre) = prefix {
            if radix == 0 || radix == pre {
                radix = pre;
                i += 2;
            }
        }
    }
    if radix == 0 {
        radix = 10;
    }
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let digits = u32::try_from(radix).unwrap_or(10);
    let end = match cs[i..].find(|c: char| c.to_digit(digits).is_none()) {
        Some(p) => p + i,
        None => cs.len(),
    };
    if end == i {
        return f64::NAN;
    }
    sign * radix_value(&cs[i..end], digits)
}

/// `parseFloat(string)`: the longest decimal literal (or `Infinity`) at
/// the start of the string.
pub(crate) fn parse_float(s: &str) -> f64 {
    let t = s.trim_start_matches(is_js_space);
    let (sign, body) = match t.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, t.strip_prefix('+').unwrap_or(t)),
    };
    if body.starts_with("Infinity") {
        return sign * f64::INFINITY;
    }
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    // an exponent counts only when digits follow it
    let mut end = i;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let first = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > first {
            end = j;
        }
    }
    if end == 0 {
        return f64::NAN;
    }
    body[..end]
        .parse::<f64>()
        .map(|v| sign * v)
        .unwrap_or(f64::NAN)
}

