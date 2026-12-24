#[allow(unused_imports)]
use crate::prelude::*;
use core::hash::{Hash, Hasher};

use crate::shared_byte::SharedByte;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SharedFrame {
    /// Réponses d'état constantes (`OK`, `PONG`…) : pas d'allocation.
    SimpleString(&'static str),
    Error(String),
    Integer(i64),
    BulkString(SharedByte),
    Array(Vec<SharedFrame>),
    Null,
    /// Tableau nul (`*-1`) : `LPOP key count` sur clé absente, timeout de `BLPOP`.
    NullArray,
}

impl Hash for SharedFrame {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Use RESP prefix bytes as type discriminants (same role as FrameKind::hash_prefix)
        let prefix: u8 = match self {
            SharedFrame::SimpleString(_) => b'+',
            SharedFrame::Error(_) => b'-',
            SharedFrame::Integer(_) => b':',
            SharedFrame::BulkString(_) => b'$',
            SharedFrame::Array(_) => b'*',
            SharedFrame::Null => b'_',
            SharedFrame::NullArray => b'~',
        };
        prefix.hash(state);
        match self {
            SharedFrame::BulkString(b) => b.hash(state),
            SharedFrame::SimpleString(s) => s.hash(state),
            SharedFrame::Error(s) => s.hash(state),
            SharedFrame::Integer(i) => i.hash(state),
            SharedFrame::Array(f) => f.iter().for_each(|f| f.hash(state)),
            SharedFrame::Null | SharedFrame::NullArray => {}
        }
    }
}

impl SharedFrame {
    fn encode_len(&self) -> usize {
        match self {
            SharedFrame::BulkString(b) => 1 + digits_in(b.len()) + 2 + b.len() + 2,
            SharedFrame::Array(frames) => frames
                .iter()
                .fold(1 + digits_in(frames.len()) + 2, |m, f| m + f.encode_len()),
            SharedFrame::Null | SharedFrame::NullArray => 5, // b"$-1\r\n", b"*-1\r\n"
            SharedFrame::SimpleString(s) => 1 + s.len() + 2,
            SharedFrame::Error(s) => 1 + s.len() + 2,
            SharedFrame::Integer(i) => {
                let prefix = usize::from(*i < 0);
                let digits = digits_in(i.unsigned_abs() as usize);
                1 + digits + 2 + prefix
            }
        }
    }
}

#[inline]
fn digits_in(mut n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut d = 0;
    while n > 0 {
        d += 1;
        n /= 10;
    }
    d
}

// ---------------------------------------------------------------------------
// RESP2 encoder — zero-alloc, no external deps
// ---------------------------------------------------------------------------

#[inline]
/// Décimal de `n`, écrit directement dans la place libre de `dst`, des unités vers la
/// gauche. Pas de tampon intermédiaire : des chiffres écrits octet par octet puis relus par
/// `memcpy` en mots de 2 à 8 octets faisaient échouer le transfert store→load (le
/// chargement attend que les écritures aboutissent ; ~70 cycles par commande sur
/// LPUSH/RPOP, mesuré le 2026-12-05, OPTIM_NOTES.md).
pub fn write_usize(dst: &mut Vec<u8>, mut n: usize) {
    let len = n.checked_ilog10().map_or(1, |l| l as usize + 1);
    dst.reserve(len);
    let at = dst.len();
    // SAFETY: `len` octets réservés après `at`, tous écrits avant `set_len`.
    unsafe {
        let p = dst.as_mut_ptr().add(at);
        let mut i = len;
        loop {
            i -= 1;
            *p.add(i) = b'0' + (n % 10) as u8;
            n /= 10;
            if i == 0 {
                break;
            }
        }
        dst.set_len(at + len);
    }
}

#[inline]
fn write_i64(dst: &mut Vec<u8>, n: i64) {
    if n < 0 {
        dst.push(b'-');
        write_usize(dst, n.unsigned_abs() as usize);
    } else {
        write_usize(dst, n as usize);
    }
}

fn encode_frame(dst: &mut Vec<u8>, frame: &SharedFrame) {
    match frame {
        SharedFrame::SimpleString(s) => {
            dst.push(b'+');
            dst.extend_from_slice(s.as_bytes());
            dst.extend_from_slice(b"\r\n");
        }
        SharedFrame::Error(s) => {
            dst.push(b'-');
            // Un message cite parfois des octets du client (nom de commande, option) : un
            // CR ou LF y couperait la réponse en deux. Remplacés par une espace, comme Redis.
            dst.extend(s.bytes().map(|b| if matches!(b, b'\r' | b'\n') { b' ' } else { b }));
            dst.extend_from_slice(b"\r\n");
        }
        SharedFrame::Integer(i) => {
            dst.push(b':');
            write_i64(dst, *i);
            dst.extend_from_slice(b"\r\n");
        }
        SharedFrame::BulkString(bytes) => {
            dst.push(b'$');
            write_usize(dst, bytes.len());
            dst.extend_from_slice(b"\r\n");
            dst.extend_from_slice(bytes.as_slice());
            dst.extend_from_slice(b"\r\n");
        }
        SharedFrame::Array(frames) => {
            dst.push(b'*');
            write_usize(dst, frames.len());
            dst.extend_from_slice(b"\r\n");
            for f in frames {
                encode_frame(dst, f);
            }
        }
        SharedFrame::Null => {
            dst.extend_from_slice(b"$-1\r\n");
        }
        SharedFrame::NullArray => {
            dst.extend_from_slice(b"*-1\r\n");
        }
    }
}

pub fn extend_encode(dst: &mut Vec<u8>, frame: &SharedFrame) {
    dst.reserve(frame.encode_len());
    encode_frame(dst, frame);
}

/// `*n\r\n` : en-tête de tableau, pour les réponses encodées sans `SharedFrame`.
pub fn encode_array_len(dst: &mut Vec<u8>, n: usize) {
    dst.push(b'*');
    write_usize(dst, n);
    dst.extend_from_slice(b"\r\n");
}

/// `$len\r\n<bytes>\r\n` : une seule réservation, écritures directes (les réponses
/// à plusieurs éléments en enchaînent beaucoup).
#[inline]
pub fn encode_bulk(dst: &mut Vec<u8>, bytes: &[u8]) {
    let n = bytes.len();
    let digits = n.checked_ilog10().map_or(1, |l| l as usize + 1);
    let total = 1 + digits + 2 + n + 2;
    dst.reserve(total);
    let at = dst.len();
    // SAFETY: `total` octets réservés après `at`, tous écrits avant `set_len`.
    unsafe {
        let p = dst.as_mut_ptr().add(at);
        *p = b'$';
        let mut v = n;
        let mut i = digits;
        loop {
            i -= 1;
            *p.add(1 + i) = b'0' + (v % 10) as u8;
            v /= 10;
            if i == 0 {
                break;
            }
        }
        let q = p.add(1 + digits);
        q.cast::<[u8; 2]>().write_unaligned(*b"\r\n");
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), q.add(2), n);
        q.add(2 + n).cast::<[u8; 2]>().write_unaligned(*b"\r\n");
        dst.set_len(at + total);
    }
}

#[cfg(test)]
mod digits_tests {
    use super::*;
    use alloc::{format, vec::Vec};

    /// `write_usize` écrit en place, sans tampon : même texte que `format!`.
    #[test]
    fn write_usize_matches_format() {
        for n in [0usize, 1, 9, 10, 11, 99, 100, 101, 999_999, 1_000_000, 12_345_678_901, usize::MAX - 1, usize::MAX] {
            let mut v: Vec<u8> = b"x".to_vec();
            write_usize(&mut v, n);
            assert_eq!(v, format!("x{n}").into_bytes(), "{n}");
        }
        let mut v = Vec::new();
        write_i64(&mut v, i64::MIN);
        assert_eq!(v, format!("{}", i64::MIN).into_bytes());
    }
}
