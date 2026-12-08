//! Money: `Usd`, `Price`, `Hold`, `Split`, `MissFactor`. The representation (millionths of a
//! dollar) is private everywhere; the one raw view is `Usd::micro_usd`.

use std::fmt;

/// 1 dollar in the private unit.
const PER_DOLLAR: i64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum UsdError {
    #[error("amount does not fit in a Usd")]
    TooLarge,
    #[error("not a dollar amount")]
    Malformed,
    #[error("more than six fractional digits")]
    TooPrecise,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum HoldError {
    #[error("hold overflows")]
    Overflow,
    #[error("hold is zero")]
    Zero,
}

/// A dollar amount. Representation (millionths of a dollar) private: no tuple constructor, no
/// `From<number>`, no serde, no float, no saturating math. 0 <= v <= i64::MAX millionths.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Usd(i64);

impl Usd {
    pub const ZERO: Self = Usd(0);

    pub const fn dollars(d: u32) -> Self {
        Usd(d as i64 * PER_DOLLAR)
    }

    pub const fn cents(c: u32) -> Self {
        Usd(c as i64 * (PER_DOLLAR / 100))
    }

    /// Runtime text (config, wire): "0.005", "$100", "100". Grammar: DETAIL Stated (10).
    pub fn parse(s: &str) -> Result<Self, UsdError> {
        match parse_micro(s.as_bytes()) {
            Ok(n) => Ok(Usd(n)),
            Err(e) => Err(e),
        }
    }

    /// The ONE raw view, for a wire value; the unit is in the name. Unsigned because a `Usd` is never
    /// negative, and the same type `from_micro_usd` takes, so a value round-trips without a cast.
    pub fn micro_usd(self) -> u64 {
        self.0.unsigned_abs()
    }

    /// The raw view a Postgres `bigint` column takes (it has no unsigned type); the way back is
    /// `from_col`, which refuses a negative.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn col(self) -> i64 {
        self.0
    }

    /// `|self - other|`: both are non-negative, so it always fits.
    pub(crate) fn distance(self, other: Usd) -> Usd {
        if self.0 >= other.0 {
            Usd(self.0 - other.0)
        } else {
            Usd(other.0 - self.0)
        }
    }

    /// The one raw way in; `Err(TooLarge)` above `i64::MAX` millionths, the most a column holds.
    pub fn from_micro_usd(n: u64) -> Result<Self, UsdError> {
        match i64::try_from(n) {
            Ok(v) => Ok(Usd(v)),
            Err(_) => Err(UsdError::TooLarge),
        }
    }

    pub fn checked_add(self, o: Self) -> Option<Self> {
        self.0.checked_add(o.0).map(Usd)
    }

    pub fn checked_sub(self, o: Self) -> Option<Self> {
        match self.0.checked_sub(o.0) {
            Some(v) if v >= 0 => Some(Usd(v)),
            _ => None,
        }
    }

    /// A value read back from a column. A negative number is a corrupt row, the caller decides.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn from_col(n: i64) -> Option<Self> {
        (n >= 0).then_some(Usd(n))
    }

    /// A policy knob's millionths as money. Every knob is a `NonZeroU32`, which always fits, so this has no failure to report. Only
    /// the Postgres ledger reads a policy: the fake is handed a `Usd` directly.
    #[cfg(feature = "pg")]
    pub(crate) const fn from_knob(knob: std::num::NonZeroU32) -> Self {
        Usd(knob.get() as i64)
    }

    /// `ceil(self * num / den)` in u128; `None` when the result does not fit.
    pub(crate) fn checked_mul_div_ceil(self, num: u128, den: u128) -> Option<Self> {
        let prod = (self.0 as u128).checked_mul(num)?;
        let q = prod.checked_add(den - 1)? / den;
        match i64::try_from(q) {
            Ok(v) => Some(Usd(v)),
            Err(_) => None,
        }
    }
}

impl fmt::Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / PER_DOLLAR;
        let frac = self.0 % PER_DOLLAR;
        let mut digits = format!("{frac:06}");
        while digits.len() > 2 && digits.ends_with('0') {
            digits.pop();
        }
        write!(f, "${whole}.{digits}")
    }
}

impl fmt::Debug for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Usd({self})")
    }
}

/// `parse` and `Price::lit` share this parser, so the grammar is one thing. `const` so a bad
/// literal is a compile error in a `const`. Order of refusal: shape (`Malformed`), then
/// `TooPrecise`, then `TooLarge`; it walks the bytes by slice pattern, never by index.
const fn parse_micro(input: &[u8]) -> Result<i64, UsdError> {
    let mut rest = match input {
        [b'$', tail @ ..] => tail,
        other => other,
    };
    let mut whole: i64 = 0;
    let mut too_large = false;
    let mut whole_digits = 0usize;
    while let [d @ b'0'..=b'9', tail @ ..] = rest {
        let digit = (*d - b'0') as i64;
        whole = match whole.checked_mul(10) {
            Some(w) => match w.checked_add(digit) {
                Some(x) => x,
                None => {
                    too_large = true;
                    0
                }
            },
            None => {
                too_large = true;
                0
            }
        };
        whole_digits += 1;
        rest = tail;
    }
    if whole_digits == 0 {
        return Err(UsdError::Malformed);
    }
    let mut frac: i64 = 0;
    let mut frac_digits = 0usize;
    if let [b'.', tail @ ..] = rest {
        rest = tail;
        while let [d @ b'0'..=b'9', tail @ ..] = rest {
            if frac_digits < 6 {
                frac = frac * 10 + (*d - b'0') as i64;
            }
            frac_digits += 1;
            rest = tail;
        }
        if frac_digits == 0 {
            return Err(UsdError::Malformed);
        }
    }
    if !rest.is_empty() {
        return Err(UsdError::Malformed);
    }
    if frac_digits > 6 {
        return Err(UsdError::TooPrecise);
    }
    let mut k = frac_digits;
    while k < 6 {
        frac *= 10;
        k += 1;
    }
    if too_large {
        return Err(UsdError::TooLarge);
    }
    match whole.checked_mul(PER_DOLLAR) {
        Some(w) => match w.checked_add(frac) {
            Some(total) => Ok(total),
            None => Err(UsdError::TooLarge),
        },
        None => Err(UsdError::TooLarge),
    }
}

/// A flat price: a dollar amount that is NOT ZERO, by construction. It IS the hold when passed to
/// `pay` (`From<Price> for Hold`), and the argument of `at_price`. No `From<Usd>`, no Default, no
/// serde, and no way back out to a `Usd` at the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Price(Usd);

impl Price {
    /// For consts: `Price::lit("0.005")`. Zero, malformed, too precise or too large is a COMPILE
    /// error in a const (a startup panic in a `let`).
    pub const fn lit(s: &'static str) -> Price {
        match parse_micro(s.as_bytes()) {
            Ok(0) => panic!("Price::lit: a price cannot be zero"),
            Ok(n) => Price(Usd(n)),
            Err(UsdError::Malformed) => panic!("Price::lit: not a dollar amount"),
            Err(UsdError::TooPrecise) => panic!("Price::lit: more than six fractional digits"),
            Err(UsdError::TooLarge) => panic!("Price::lit: too large"),
        }
    }

    /// A price computed at runtime: `Err(Zero)` for zero.
    pub fn new(u: Usd) -> Result<Price, HoldError> {
        if u == Usd::ZERO {
            Err(HoldError::Zero)
        } else {
            Ok(Price(u))
        }
    }

    /// `self × quantity`: the total cost for that many units at this per-unit price. `Err(Overflow)`
    /// when the product exceeds `i64::MAX` micro-usd (~$9.2 quadrillion). Never zero: a non-zero
    /// price times a non-zero count is always positive.
    pub fn checked_mul(self, quantity: std::num::NonZeroU64) -> Result<Price, HoldError> {
        let product = (self.0 .0 as u128)
            .checked_mul(quantity.get() as u128)
            .ok_or(HoldError::Overflow)?;
        match i64::try_from(product) {
            Ok(v) => Ok(Price(Usd(v))),
            Err(_) => Err(HoldError::Overflow),
        }
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn usd(self) -> Usd {
        self.0
    }
}

/// Parts per thousand; 0 = no margin; no ceiling; no Default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MissFactor(u32);

impl MissFactor {
    pub const fn from_per_mille(n: u32) -> Self {
        MissFactor(n)
    }
}

/// Named fields: `estimated` carries the margin, `enforced` is transport-bounded (may be ZERO).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Split {
    pub estimated: Usd,
    pub enforced: Usd,
    pub miss: MissFactor,
}

/// ONE amount, the UPPER BOUND of the call's cost: admission counts it; an Unknown close keeps it
/// counted; a stated settle releases the difference. The amount is the CALLER's claim: budget
/// cannot know a true price, so a hold below the real cost is possible and is bounded by Overrun,
/// not prevented. No public accessor: a hold is not a cost. It is also what a read gives back for
/// a call that stayed Unknown (`Charge::Unknown { bound }`), so the price you declared and the bound
/// you read are one type and `==` says whether they are one number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hold {
    amount: Usd,
    kind: HoldKind,
}

code_enum! {
    /// Which constructor made a hold; recorded on the row, never read by admission.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum HoldKind {
        Split => "split",
        Flat => "flat",
        Purchase => "purchase",
    }
}

impl From<Price> for Hold {
    fn from(p: Price) -> Self {
        Hold {
            amount: p.0,
            kind: HoldKind::Flat,
        }
    }
}

impl Hold {
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn purchase(price: Price) -> Self {
        Hold { amount: price.0, kind: HoldKind::Purchase }
    }

    /// amount = ceil(estimated x (1000+miss)/1000) + enforced, in u128; Overflow is checked
    /// before Zero.
    pub fn split(s: Split) -> Result<Hold, HoldError> {
        let margined = s
            .estimated
            .checked_mul_div_ceil(1000 + s.miss.0 as u128, 1000)
            .ok_or(HoldError::Overflow)?;
        let amount = margined
            .checked_add(s.enforced)
            .ok_or(HoldError::Overflow)?;
        if amount == Usd::ZERO {
            return Err(HoldError::Zero);
        }
        Ok(Hold {
            amount,
            kind: HoldKind::Split,
        })
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn amount(self) -> Usd {
        self.amount
    }

    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn kind(self) -> HoldKind {
        self.kind
    }

    /// Rebuilds a hold from stored numbers (a row's held and hold_kind). `None` for a zero.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn from_row(amount: Usd, kind: HoldKind) -> Option<Hold> {
        (amount != Usd::ZERO).then_some(Hold { amount, kind })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "unit tests assert by panicking")]
    use super::*;

    #[test]
    fn grammar() {
        assert_eq!(Usd::parse("1").unwrap(), Usd::dollars(1));
        assert_eq!(Usd::parse("$100").unwrap().micro_usd(), 100_000_000);
        assert_eq!(Usd::parse("0.0000001"), Err(UsdError::TooPrecise));
        for bad in [
            " 1", "1,000", "1_000", "1e3", "-1", "-0", ".5", "1.", "+1", "$", "",
        ] {
            assert_eq!(Usd::parse(bad), Err(UsdError::Malformed), "{bad:?}");
        }
        assert_eq!(Usd::parse("9223372036854775808"), Err(UsdError::TooLarge));
    }

    #[test]
    fn display() {
        for (micro, shown) in [
            (0u64, "$0.00"),
            (1, "$0.000001"),
            (5_000, "$0.005"),
            (20, "$0.00002"),
            (1_000_000, "$1.00"),
            (1_234_567_800, "$1234.5678"),
        ] {
            assert_eq!(Usd::from_micro_usd(micro).unwrap().to_string(), shown);
        }
    }

    #[test]
    fn split_ceils_and_checks_overflow_before_zero() {
        let h = Hold::split(Split {
            estimated: Usd::from_micro_usd(1).unwrap(),
            enforced: Usd::ZERO,
            miss: MissFactor::from_per_mille(1),
        })
        .unwrap();
        assert_eq!(h.amount().micro_usd(), 2);
        assert_eq!(
            Hold::split(Split {
                estimated: Usd::ZERO,
                enforced: Usd::ZERO,
                miss: MissFactor::from_per_mille(0)
            }),
            Err(HoldError::Zero)
        );
        let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
        assert_eq!(
            Hold::split(Split {
                estimated: max,
                enforced: max,
                miss: MissFactor::from_per_mille(0)
            }),
            Err(HoldError::Overflow)
        );
    }

    #[test]
    fn price_checked_mul() {
        let nz = |n: u64| std::num::NonZeroU64::new(n).unwrap();
        let one_cent = Price::lit("0.01");
        assert_eq!(one_cent.checked_mul(nz(1)).unwrap(), Price::lit("0.01"));
        assert_eq!(one_cent.checked_mul(nz(3)).unwrap(), Price::lit("0.03"));
        assert_eq!(one_cent.checked_mul(nz(5)).unwrap(), Price::lit("0.05"));
        // Any non-zero price times 2 at the i64 ceiling overflows.
        let near_max = Price::new(Usd::from_micro_usd(i64::MAX as u64).unwrap()).unwrap();
        assert_eq!(near_max.checked_mul(nz(2)), Err(HoldError::Overflow));
    }
}
