#[allow(unused_imports)]
use crate::prelude::*;
use radixox_lib::shared_byte::SharedByte;

use crate::OxidArt;
use crate::value::{IntError, Value};

/// Error type for counter operations.
#[derive(Debug, PartialEq, Eq)]
pub enum CounterError {
    /// The stored value is not a valid integer.
    NotAnInteger,
    /// The operation would overflow i64.
    Overflow,
}

impl From<IntError> for CounterError {
    fn from(e: IntError) -> Self {
        match e {
            IntError::NotAnInteger => CounterError::NotAnInteger,
            IntError::Overflow => CounterError::Overflow,
        }
    }
}

impl OxidArt {
    /// Increments the integer value of a key by `delta`.
    ///
    /// Single tree traversal: finds the node, uses Value::incr() in-place.
    /// If the key does not exist (or is expired), it is initialized to `Int(delta)`.
    /// Existing TTL is preserved.
    pub fn incrby(&mut self, key: SharedByte, delta: i64) -> Result<i64, CounterError> {
        if let Some(mut val) = self.value_mut(&key) {
            return Ok(val.incr(delta)?);
        }

        // Key doesn't exist or expired — create as Int directly
        self.set(key, Value::Int(delta));
        Ok(delta)
    }

    /// Increments the integer value of a key by 1.
    #[inline]
    pub fn incr(&mut self, key: SharedByte) -> Result<i64, CounterError> {
        self.incrby(key, 1)
    }

    /// Decrements the integer value of a key by 1.
    #[inline]
    pub fn decr(&mut self, key: SharedByte) -> Result<i64, CounterError> {
        self.incrby(key, -1)
    }

    /// Decrements the integer value of a key by `delta`.
    #[inline]
    pub fn decrby(&mut self, key: SharedByte, delta: i64) -> Result<i64, CounterError> {
        self.incrby(key, delta.wrapping_neg())
    }
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    #[allow(unused_imports)]
    use std::{dbg, eprintln, print, println, thread_local};
    use super::*;

    #[test]
    fn incr_new_key() {
        let mut tree = OxidArt::new();
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(1));
    }

    #[test]
    fn incr_existing() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("counter"),
            Value::String(SharedByte::from_str("10")),
        );
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(11));
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(12));
    }

    #[test]
    fn decr_below_zero() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("counter"),
            Value::String(SharedByte::from_str("1")),
        );
        assert_eq!(tree.decr(SharedByte::from_str("counter")), Ok(0));
        assert_eq!(tree.decr(SharedByte::from_str("counter")), Ok(-1));
    }

    #[test]
    fn incrby_amount() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("counter"),
            Value::String(SharedByte::from_str("100")),
        );
        assert_eq!(tree.incrby(SharedByte::from_str("counter"), 50), Ok(150));
    }

    #[test]
    fn decrby_amount() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("counter"),
            Value::String(SharedByte::from_str("100")),
        );
        assert_eq!(tree.decrby(SharedByte::from_str("counter"), 30), Ok(70));
    }

    #[test]
    fn not_an_integer() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("name"),
            Value::String(SharedByte::from_str("alice")),
        );
        assert_eq!(
            tree.incr(SharedByte::from_str("name")),
            Err(CounterError::NotAnInteger)
        );
    }

    /// Seule l'écriture canonique d'un entier se compte (Redis) ; le reste n'est pas touché.
    #[test]
    fn only_canonical_integers_count() {
        let mut tree = OxidArt::new();
        for s in ["007", "+5", "-0", "-07", "00", "", "-", " 1", "9223372036854775808"] {
            tree.set(SharedByte::from_str("k"), Value::String(SharedByte::from_str(s)));
            assert_eq!(tree.incr(SharedByte::from_str("k")), Err(CounterError::NotAnInteger), "{s:?}");
            assert_eq!(tree.get(b"k"), Some(Value::String(SharedByte::from_str(s))));
            tree.cmd_hset(b"h", &[("f", s)], None).unwrap();
            assert!(tree.cmd_hincrby(b"h", "f", 1).is_err(), "{s:?}");
        }
        for (s, n) in [("0", 0i64), ("-7", -7), ("10", 10), ("-9223372036854775808", i64::MIN), ("9223372036854775807", i64::MAX)] {
            tree.set(SharedByte::from_str("k"), Value::String(SharedByte::from_str(s)));
            assert_eq!(tree.incrby(SharedByte::from_str("k"), 0), Ok(n));
            tree.cmd_hset(b"h", &[("f", s)], None).unwrap();
            assert_eq!(tree.cmd_hincrby(b"h", "f", 0).ok(), Some(n));
        }
    }

    #[test]
    fn overflow() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("big"),
            Value::String(SharedByte::from_str(&i64::MAX.to_string())),
        );
        assert_eq!(
            tree.incr(SharedByte::from_str("big")),
            Err(CounterError::Overflow)
        );
    }

    #[test]
    fn negative_value() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("neg"),
            Value::String(SharedByte::from_str("-5")),
        );
        assert_eq!(tree.incr(SharedByte::from_str("neg")), Ok(-4));
    }

    #[test]
    fn incr_converts_to_int() {
        let mut tree = OxidArt::new();
        tree.set(
            SharedByte::from_str("counter"),
            Value::String(SharedByte::from_str("42")),
        );
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(43));
        // Should now be Value::Int internally
        let val = tree.get(b"counter").unwrap();
        assert!(matches!(&val, &Value::Int(43)));
    }

    #[test]
    fn expired_key_resets() {
        let mut tree = OxidArt::new();
        tree.set_now(100);
        tree.set_ttl(
            SharedByte::from_str("counter"),
            core::time::Duration::from_secs(10),
            Value::String(SharedByte::from_str("50")),
        );
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(51));

        tree.set_now(200);
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(1));
    }

    #[test]
    fn preserves_ttl() {
        let mut tree = OxidArt::new();
        tree.set_now(100);
        tree.set_ttl(
            SharedByte::from_str("counter"),
            core::time::Duration::from_secs(60),
            Value::String(SharedByte::from_str("10")),
        );
        assert_eq!(tree.incr(SharedByte::from_str("counter")), Ok(11));
        let ttl = tree.get_ttl(SharedByte::from_str("counter"));
        assert!(matches!(ttl, crate::TtlResult::KeyWithTtl(_)));
    }
}
