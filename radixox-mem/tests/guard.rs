//! Lectures et écritures hors bornes : chaque zone finit (ou commence) contre une page
//! interdite, un octet de trop est un SIGSEGV. Recouvrements autour de `REP_MIN` et de la
//! taille même.

use radixox_mem::{REP_MIN, bcmp, memcmp, memcpy, memmove, memset, strlen};

const PG: usize = 4096;
/// Pages accessibles de chaque zone.
const PAGES: usize = 3;

unsafe extern "C" {
    fn mmap(a: *mut u8, n: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(a: *mut u8, n: usize, prot: i32) -> i32;
}

/// `[interdite][PAGES accessibles][interdite]` : début de la partie accessible.
fn guarded() -> *mut u8 {
    unsafe {
        let p = mmap(core::ptr::null_mut(), (PAGES + 2) * PG, 0, 0x22, -1, 0);
        assert_ne!(p as isize, -1);
        assert_eq!(mprotect(p.add(PG), PAGES * PG, 3), 0);
        p.add(PG)
    }
}

fn sizes() -> impl Iterator<Item = usize> {
    (0..=520).chain(REP_MIN - 70..=REP_MIN + 70).chain([4095, 4096, 4097, 8000, PAGES * PG])
}

#[test]
fn nothing_outside_the_bounds_is_touched() {
    let (a, b) = (guarded(), guarded());
    let len = PAGES * PG;
    unsafe {
        for i in 0..len {
            a.add(i).write((i * 7 + i / 251) as u8);
        }
        for n in sizes() {
            // aux deux bouts, source et destination
            for (s, d) in [(0, 0), (len - n, len - n), (0, len - n), (len - n, 0)] {
                let (s, d) = (a.add(s), b.add(d));
                let src = core::slice::from_raw_parts(s, n);
                memcpy(d, s, n);
                assert_eq!(core::slice::from_raw_parts(d, n), src, "memcpy {n}");
                assert_eq!(memcmp(d, s, n), 0, "memcmp {n}");
                assert_eq!(bcmp(d, s, n), 0, "bcmp {n}");
                memset(d, 0x5A, n);
                assert!(core::slice::from_raw_parts(d, n).iter().all(|&x| x == 0x5A), "memset {n}");
                memmove(d, s, n);
                assert_eq!(core::slice::from_raw_parts(d, n), src, "memmove {n}");
                if n > 0 {
                    // chaîne terminée au dernier octet de la zone
                    memset(d, 0x5A, n);
                    d.add(n - 1).write(0);
                    assert_eq!(strlen(d), n - 1, "strlen {n}");
                }
            }
        }
    }
}

#[test]
fn memmove_overlaps_around_every_threshold() {
    for n in [1usize, 31, 32, 63, 64, 65, 95, 96, 97, 128, 200, REP_MIN - 1, REP_MIN, REP_MIN + 1, 3000, 5000] {
        for by in (0..=130).chain([n - 1, n, n + 1, REP_MIN - 1, REP_MIN, REP_MIN + 1, n / 2]) {
            for up in [true, false] {
                let mut buf: Vec<u8> = (0..n + by + 128).map(|i| (i * 13 + i / 255) as u8).collect();
                let (s, d) = if up { (64, 64 + by) } else { (64 + by, 64) };
                let mut want = buf.clone();
                want.copy_within(s..s + n, d);
                let p = buf.as_mut_ptr();
                unsafe { memmove(p.add(d), p.add(s), n) };
                assert!(buf == want, "n {n} écart {by} vers le haut {up}");
            }
        }
    }
}
