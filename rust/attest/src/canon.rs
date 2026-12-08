//! One canonical byte form for any answer, so a digest of it means the same
//! thing in every process, whatever the answer type is made of.
//!
//! Hashing `serde_json::to_vec` would not: a `HashMap` iterates in a
//! different order per process, struct fields move when someone reorders
//! them, and one feature flag anywhere in the build graph changes how JSON
//! maps print. This serializer fixes all three: map entries are sorted by
//! their own canonical bytes, structs are maps keyed by field name, and
//! nothing depends on the order the type declares things in.
//!
//! Two more rules exist because a row that cannot be read back is a row you paid for twice:
//! an integer is its value and not its Rust type (`5u32` and `5i64` are one number, the same
//! rule `encoding.rs` uses for questions), and `-0.0` is `0.0` (a database `jsonb` column
//! hands `-0.0` back as `0.0`, and the digest written beside the row must survive that).
//!
//! A `serde_json::Number` is digested as the number it is, whichever way the build spells it:
//! with `arbitrary_precision` anywhere in the build graph it serializes as a private one-field
//! struct holding the digits, which would otherwise be digested as a map and move every
//! `serde_json::Value` answer's digest with a feature flag some other crate turned on.

use core::fmt;
use serde::ser::{self, Serialize};

/// An answer or basis that cannot be recorded, with the reason.
#[derive(Debug)]
pub(crate) struct Unrecordable(pub(crate) String);

impl fmt::Display for Unrecordable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot be recorded: {}", self.0)
    }
}

impl std::error::Error for Unrecordable {}

impl ser::Error for Unrecordable {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Unrecordable(msg.to_string())
    }
}

pub(crate) fn to_bytes<T: ?Sized + Serialize>(v: &T) -> Result<Vec<u8>, Unrecordable> {
    let mut out = Vec::new();
    v.serialize(Canon { out: &mut out })?;
    Ok(out)
}

fn framed(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn int(out: &mut Vec<u8>, bytes: [u8; 17]) {
    out.push(b'i');
    out.extend_from_slice(&bytes);
}

fn float(out: &mut Vec<u8>, v: f64) -> Result<(), Unrecordable> {
    // JSON writes NaN and infinity as null, which then fails to read back as a
    // number: a row you paid for and cannot open. Refuse at the door instead.
    if !v.is_finite() {
        return Err(Unrecordable("a float answer must be finite (NaN and infinity do not survive storage)".into()));
    }
    // `v + 0.0` is the one arithmetic spelling of "negative zero becomes zero".
    out.push(b'f');
    out.extend_from_slice(&(v + 0.0).to_bits().to_be_bytes());
    Ok(())
}

struct Canon<'a> {
    out: &'a mut Vec<u8>,
}

struct Seq<'a> {
    out: &'a mut Vec<u8>,
    head: Vec<u8>,
    // The elements keep their order, so they are written straight into one buffer (a sequence needs no
    // per-element buffer; only a map does, to sort).
    body: Vec<u8>,
    n: u64,
}

struct Map<'a> {
    out: &'a mut Vec<u8>,
    head: Vec<u8>,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    key: Option<Vec<u8>>,
    /// Set only for serde_json's private number struct, whose one field is the number's text.
    is_number: bool,
    number: Option<String>,
}

/// The name serde_json gives the struct a `Number` serializes as under `arbitrary_precision`.
const JSON_NUMBER: &str = "$serde_json::private::Number";

fn number_from_text(out: &mut Vec<u8>, text: &str) -> Result<(), Unrecordable> {
    let spelled_as_float = text.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'));
    if !spelled_as_float {
        if let Ok(v) = text.parse::<i128>() {
            int(out, crate::encoding::int_bytes_signed(v));
            return Ok(());
        }
        if let Ok(v) = text.parse::<u128>() {
            int(out, crate::encoding::int_bytes(false, v));
            return Ok(());
        }
    }
    match text.parse::<f64>() {
        Ok(v) => float(out, v),
        Err(_) => Err(Unrecordable(format!("a number that is neither an integer nor a finite float: {text}"))),
    }
}

fn variant_head(name: &str) -> Vec<u8> {
    let mut h = Vec::new();
    framed(&mut h, b'V', name.as_bytes());
    h
}

impl<'a> Seq<'a> {
    fn push<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        v.serialize(Canon { out: &mut self.body })?;
        self.n += 1;
        Ok(())
    }
    fn finish(self) {
        self.out.extend_from_slice(&self.head);
        self.out.push(b'q');
        self.out.extend_from_slice(&self.n.to_be_bytes());
        self.out.extend_from_slice(&self.body);
    }
}

impl<'a> Map<'a> {
    fn finish(mut self) -> Result<(), Unrecordable> {
        if self.is_number {
            let text = self.number.take().ok_or_else(|| Unrecordable("a number struct without its digits".into()))?;
            return number_from_text(self.out, &text);
        }
        // Sorting by the encoded key is what makes a HashMap's iteration order
        // and a struct's field order irrelevant to the digest.
        self.entries.sort();
        self.out.extend_from_slice(&self.head);
        self.out.push(b'm');
        self.out.extend_from_slice(&(self.entries.len() as u64).to_be_bytes());
        for (k, v) in &self.entries {
            self.out.extend_from_slice(k);
            self.out.extend_from_slice(v);
        }
        Ok(())
    }
    fn field<T: ?Sized + Serialize>(&mut self, name: &str, v: &T) -> Result<(), Unrecordable> {
        if self.is_number {
            // The one field is the digits as a string, framed by `serialize_str`: tag, length, bytes.
            let framed_text = to_bytes(v)?;
            let digits = match (framed_text.first(), framed_text.get(9..)) {
                (Some(b's'), Some(bytes)) => core::str::from_utf8(bytes).map_err(|e| Unrecordable(format!("a number struct whose digits are not text ({e})")))?,
                _ => return Err(Unrecordable("a number struct whose digits are not text".into())),
            };
            self.number = Some(digits.to_owned());
            return Ok(());
        }
        let mut k = Vec::new();
        framed(&mut k, b's', name.as_bytes());
        self.entries.push((k, to_bytes(v)?));
        Ok(())
    }
}

impl<'a> ser::Serializer for Canon<'a> {
    type Ok = ();
    type Error = Unrecordable;
    type SerializeSeq = Seq<'a>;
    type SerializeTuple = Seq<'a>;
    type SerializeTupleStruct = Seq<'a>;
    type SerializeTupleVariant = Seq<'a>;
    type SerializeMap = Map<'a>;
    type SerializeStruct = Map<'a>;
    type SerializeStructVariant = Map<'a>;

    fn serialize_bool(self, v: bool) -> Result<(), Unrecordable> {
        self.out.extend_from_slice(&[b'b', v as u8]);
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> Result<(), Unrecordable> {
        self.serialize_i128(i128::from(v))
    }
    fn serialize_i16(self, v: i16) -> Result<(), Unrecordable> {
        self.serialize_i128(i128::from(v))
    }
    fn serialize_i32(self, v: i32) -> Result<(), Unrecordable> {
        self.serialize_i128(i128::from(v))
    }
    fn serialize_i64(self, v: i64) -> Result<(), Unrecordable> {
        self.serialize_i128(i128::from(v))
    }
    fn serialize_i128(self, v: i128) -> Result<(), Unrecordable> {
        int(self.out, crate::encoding::int_bytes_signed(v));
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> Result<(), Unrecordable> {
        self.serialize_u128(u128::from(v))
    }
    fn serialize_u16(self, v: u16) -> Result<(), Unrecordable> {
        self.serialize_u128(u128::from(v))
    }
    fn serialize_u32(self, v: u32) -> Result<(), Unrecordable> {
        self.serialize_u128(u128::from(v))
    }
    fn serialize_u64(self, v: u64) -> Result<(), Unrecordable> {
        self.serialize_u128(u128::from(v))
    }
    fn serialize_u128(self, v: u128) -> Result<(), Unrecordable> {
        int(self.out, crate::encoding::int_bytes(false, v));
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), Unrecordable> {
        float(self.out, v as f64)
    }
    fn serialize_f64(self, v: f64) -> Result<(), Unrecordable> {
        float(self.out, v)
    }
    fn serialize_char(self, v: char) -> Result<(), Unrecordable> {
        self.out.push(b'c');
        self.out.extend_from_slice(&(v as u32).to_be_bytes());
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), Unrecordable> {
        framed(self.out, b's', v.as_bytes());
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Unrecordable> {
        framed(self.out, b'y', v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), Unrecordable> {
        self.out.push(b'n');
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), Unrecordable> {
        self.out.push(b'o');
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Unrecordable> {
        self.out.push(b'z');
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Unrecordable> {
        self.serialize_unit()
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<(), Unrecordable> {
        framed(self.out, b'V', variant.as_bytes());
        self.out.push(b'z');
        Ok(())
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, v: &T) -> Result<(), Unrecordable> {
        v.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<(), Unrecordable> {
        framed(self.out, b'V', variant.as_bytes());
        v.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Seq<'a>, Unrecordable> {
        Ok(Seq { out: self.out, head: Vec::new(), body: Vec::new(), n: 0 })
    }
    fn serialize_tuple(self, n: usize) -> Result<Seq<'a>, Unrecordable> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_struct(self, _: &'static str, n: usize) -> Result<Seq<'a>, Unrecordable> {
        self.serialize_seq(Some(n))
    }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<Seq<'a>, Unrecordable> {
        Ok(Seq { out: self.out, head: variant_head(variant), body: Vec::new(), n: 0 })
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Map<'a>, Unrecordable> {
        Ok(Map { out: self.out, head: Vec::new(), entries: Vec::new(), key: None, is_number: false, number: None })
    }
    fn serialize_struct(self, name: &'static str, _: usize) -> Result<Map<'a>, Unrecordable> {
        let mut m = self.serialize_map(None)?;
        m.is_number = name == JSON_NUMBER; // standard: serde_json's `arbitrary_precision` number marker, whose digits are RFC 8259 section 6 number text
        Ok(m)
    }
    fn serialize_struct_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<Map<'a>, Unrecordable> {
        Ok(Map { out: self.out, head: variant_head(variant), entries: Vec::new(), key: None, is_number: false, number: None })
    }
    fn is_human_readable(&self) -> bool {
        true
    }
}

impl<'a> ser::SerializeSeq for Seq<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        self.push(v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish();
        Ok(())
    }
}
impl<'a> ser::SerializeTuple for Seq<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        self.push(v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish();
        Ok(())
    }
}
impl<'a> ser::SerializeTupleStruct for Seq<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        self.push(v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish();
        Ok(())
    }
}
impl<'a> ser::SerializeTupleVariant for Seq<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        self.push(v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish();
        Ok(())
    }
}

impl<'a> ser::SerializeMap for Map<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), Unrecordable> {
        self.key = Some(to_bytes(k)?);
        Ok(())
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Unrecordable> {
        let k = self.key.take().ok_or_else(|| Unrecordable("map value without a key".into()))?;
        self.entries.push((k, to_bytes(v)?));
        Ok(())
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish()
    }
}
impl<'a> ser::SerializeStruct for Map<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, name: &'static str, v: &T) -> Result<(), Unrecordable> {
        self.field(name, v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish()
    }
}
impl<'a> ser::SerializeStructVariant for Map<'a> {
    type Ok = ();
    type Error = Unrecordable;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, name: &'static str, v: &T) -> Result<(), Unrecordable> {
        self.field(name, v)
    }
    fn end(self) -> Result<(), Unrecordable> {
        self.finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;
    use serde::Serialize;
    use std::collections::{BTreeMap, HashMap};

    #[derive(Serialize)]
    struct AB {
        a: u8,
        b: String,
    }
    #[derive(Serialize)]
    struct BA {
        b: String,
        a: u8,
    }

    #[test]
    fn field_order_and_map_order_do_not_matter() {
        let x = to_bytes(&AB { a: 1, b: "x".into() }).unwrap();
        let y = to_bytes(&BA { b: "x".into(), a: 1 }).unwrap();
        assert_eq!(x, y);
        let h1: HashMap<String, u32> = (0..50).map(|i| (format!("k{i}"), i)).collect();
        let h2: BTreeMap<String, u32> = h1.iter().map(|(k, v)| (k.clone(), *v)).collect();
        assert_eq!(to_bytes(&h1).unwrap(), to_bytes(&h2).unwrap());
    }

    #[test]
    fn different_values_differ() {
        assert_ne!(to_bytes(&Some(1u8)).unwrap(), to_bytes(&None::<u8>).unwrap());
        assert_ne!(to_bytes(&"a").unwrap(), to_bytes(&vec!["a"]).unwrap());
        assert_ne!(to_bytes(&vec![1u8, 2]).unwrap(), to_bytes(&vec![2u8, 1]).unwrap());
        assert_ne!(to_bytes(&0.5f64).unwrap(), to_bytes(&-0.5f64).unwrap());
    }

    #[test]
    fn non_finite_floats_are_refused() {
        assert!(to_bytes(&f64::NAN).is_err());
        assert!(to_bytes(&f64::INFINITY).is_err());
        assert!(to_bytes(&vec![1.5f64, f64::NEG_INFINITY]).is_err());
    }

    #[test]
    fn negative_zero_is_zero() {
        assert_eq!(to_bytes(&-0.0f64).unwrap(), to_bytes(&0.0f64).unwrap());
        assert_eq!(to_bytes(&vec![-0.0f64, 1.5]).unwrap(), to_bytes(&vec![0.0f64, 1.5]).unwrap());
        assert_ne!(to_bytes(&-0.5f64).unwrap(), to_bytes(&0.5f64).unwrap());
    }

    #[test]
    fn an_integer_is_its_value_not_its_rust_type() {
        let five = to_bytes(&5u8).unwrap();
        for other in [to_bytes(&5u32).unwrap(), to_bytes(&5u64).unwrap(), to_bytes(&5i32).unwrap(), to_bytes(&5i64).unwrap(), to_bytes(&5i128).unwrap(), to_bytes(&5u128).unwrap()] {
            assert_eq!(five, other);
        }
        assert_ne!(to_bytes(&5i64).unwrap(), to_bytes(&-5i64).unwrap());
        assert_eq!(to_bytes(&0i64).unwrap(), to_bytes(&0u64).unwrap());
        assert_ne!(to_bytes(&5u8).unwrap(), to_bytes(&5.0f64).unwrap(), "a float is not an integer");
        assert_ne!(to_bytes(&u64::MAX).unwrap(), to_bytes(&-1i64).unwrap());
        assert_ne!(to_bytes(&u128::MAX).unwrap(), to_bytes(&i128::MIN).unwrap());
    }

    #[test]
    fn questions_and_answers_agree_on_what_a_number_is() {
        // Both encoders end an integer in the same 17 bytes (sign, magnitude).
        for v in [0i128, 1, -1, 255, -256, i64::MIN as i128, u64::MAX as i128, i128::MAX, i128::MIN] {
            let a = to_bytes(&v).unwrap();
            assert_eq!(&a[a.len() - 17..], &crate::encoding::int_bytes_signed(v)[..]);
        }
    }

    #[test]
    fn integer_keys_and_wide_integers_are_fine() {
        let m: BTreeMap<u64, f64> = BTreeMap::from([(7, 1.5)]);
        assert!(to_bytes(&m).is_ok());
        assert!(to_bytes(&u128::MAX).is_ok());
    }

    #[test]
    fn a_json_number_written_as_text_digests_as_the_number_it_is() {
        // What `serde_json::Number` becomes under `arbitrary_precision`: its digits. They must digest as the typed number does,
        // or a feature some other crate turns on moves every `serde_json::Value` answer's digest.
        let digest = |text: &str| {
            let mut out = Vec::new();
            number_from_text(&mut out, text).unwrap();
            out
        };
        assert_eq!(digest("5"), to_bytes(&5u64).unwrap());
        assert_eq!(digest("-5"), to_bytes(&-5i64).unwrap());
        assert_eq!(digest("18446744073709551615"), to_bytes(&u64::MAX).unwrap());
        assert_eq!(digest("1.5"), to_bytes(&1.5f64).unwrap());
        assert_eq!(digest("1e300"), to_bytes(&1e300f64).unwrap());
        assert_eq!(digest("5.0"), to_bytes(&5.0f64).unwrap());
        assert_ne!(digest("5"), digest("5.0"), "an integer is not a float");
        assert!(number_from_text(&mut Vec::new(), "1e999").is_err(), "a number no float holds is refused, as a float answer would be");
    }
}
