use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::boxed::Box;

use rustix::io::Errno;

use super::bell::{Bell, Sleeper};
use super::region::Region;
use super::spsc::{self, Consumer, Full, Producer};
use crate::ring::{Builder, Ring, WaitArgs, enter};
use crate::thread;

const STACK: usize = 64 << 10;
/// `user_data` de l'attente futex.
const BELL: u64 = 1;
/// Message d'arrêt.
const STOP: u64 = u64::MAX;

#[test]
fn queue_is_bounded_and_batched() {
    let mut r = Region::new(spsc::cost::<u64>(4)).unwrap();
    let (mut p, mut c) = unsafe { spsc::new::<u64>(&mut r, 4) }.unwrap();
    // plusieurs tours de la file
    for round in 0..10 {
        for i in 0..4 {
            p.push(round * 10 + i).unwrap();
        }
        assert_eq!(p.push(99), Err(Full(99)));
        assert_eq!(c.pop(), None, "rien avant `publish`");
        p.publish();
        for i in 0..4 {
            assert_eq!(c.pop(), Some(round * 10 + i));
        }
        assert_eq!(c.pop(), None);
        assert_eq!(p.push(99), Err(Full(99)), "cases pas encore rendues");
        c.release();
    }
}

#[test]
fn region_is_fixed_and_counted() {
    let before = radixox_lib::pages::charged();
    let len = Region::stack_cost(STACK) + Region::cost::<u64>(3) + Region::cost::<u8>(1);
    let mut r = Region::new(len).unwrap();
    let whole = radixox_lib::pages::charged() - before;
    assert!(whole >= len as u64);
    let a = r.take::<u64>(3).unwrap();
    let b = r.take::<u8>(1).unwrap();
    assert_eq!((a.as_ptr() as usize % 64, b.as_ptr() as usize % 64), (0, 0));
    let top = r.take_stack(STACK).unwrap();
    assert_eq!(top.as_ptr() as usize % 16, 0);
    // toute la pile s'écrit
    unsafe { top.sub(STACK).write_bytes(0xAB, STACK) };
    assert!(r.take::<u8>(1 << 20).is_none(), "ne grandit pas");
    assert_eq!(radixox_lib::pages::charged() - before, whole);
    drop(r);
    assert_eq!(radixox_lib::pages::charged(), before);
}

/// Un thread sans libc qui renvoie ce qu'il reçoit, et dort dès qu'il n'a rien à faire.
struct Echo {
    ring: Ring,
    rx: Consumer<u64>,
    tx: Producer<u64>,
    bell: *const Bell,
    peer: *const Bell,
    /// Code de la première erreur (0 : aucune) : le thread ne peut pas paniquer.
    failed: AtomicU32,
}

extern "C" fn echo(arg: *mut u8) {
    // SAFETY: à ce thread seul jusqu'à sa sortie ; les cloches lui survivent.
    let e = unsafe { &mut *arg.cast::<Echo>() };
    if let Err(err) = echo_loop(e) {
        e.failed.store(err.raw_os_error() as u32, Ordering::Release);
    }
}

fn echo_loop(e: &mut Echo) -> Result<(), Errno> {
    e.ring.enable()?;
    let (bell, peer) = unsafe { (&*e.bell, &*e.peer) };
    let mut sleeper = Sleeper::new(bell, BELL);
    loop {
        let mut sent = false;
        while let Some(v) = e.rx.pop() {
            if v == STOP {
                return Ok(());
            }
            // le test n'a jamais plus de messages en vol que la file n'a de cases
            e.tx.push(v).map_err(|_| Errno::OVERFLOW)?;
            sent = true;
        }
        e.rx.release();
        if sent {
            e.tx.publish();
            if peer.must_ring() {
                peer.ring_now();
            }
        }
        match sleeper.sleep(&mut e.ring, || e.rx.is_empty(), |r| r.submit_and_wait(1)) {
            Ok(()) | Err(Errno::INTR) => {}
            Err(err) => return Err(err),
        }
        while let Some(c) = e.ring.next_cqe() {
            if c.user_data == BELL {
                sleeper.rang();
            }
        }
    }
}

/// Aucun message perdu, aucun réveil perdu : les deux côtés dorment sans arrêt, sur des lots
/// de toutes tailles. Un réveil perdu fait échouer l'attente au bout de [`LOST`].
#[test]
fn both_sides_sleep_and_nothing_is_lost() {
    const CAP: u32 = 64;
    const ROUNDS: u64 = 60_000;
    const LOST: Duration = Duration::from_secs(5);
    let cost = Region::stack_cost(STACK) + 2 * spsc::cost::<u64>(CAP);
    let mut region = Region::new(cost).unwrap();
    let (mut tx, w_rx) = unsafe { spsc::new::<u64>(&mut region, CAP) }.unwrap();
    let (w_tx, mut rx) = unsafe { spsc::new::<u64>(&mut region, CAP) }.unwrap();
    let stack = region.take_stack(STACK).unwrap();
    let (mine, theirs) = (Box::new(Bell::default()), Box::new(Bell::default()));
    let build = |disabled: bool| {
        let mut b = Builder::new();
        b.single_issuer().defer_taskrun().taskrun_flag();
        if disabled {
            b.disabled();
        }
        b.build(8).unwrap()
    };
    let echo_state = Box::into_raw(Box::new(Echo {
        ring: build(true),
        rx: w_rx,
        tx: w_tx,
        bell: &*theirs,
        peer: &*mine,
        failed: AtomicU32::new(0),
    }));
    let tid = AtomicU32::new(0);
    unsafe { thread::spawn(stack, &tid, echo, echo_state.cast()) }.unwrap();

    let mut ring = build(false);
    let mut sleeper = Sleeper::new(&mine, BELL);
    let (mut next, mut expected, mut rung, mut slept) = (0u64, 0u64, 0u64, 0u64);
    for round in 0..ROUNDS {
        for _ in 0..1 + round % CAP as u64 {
            tx.push(next).unwrap();
            next += 1;
        }
        tx.publish();
        if theirs.must_ring() {
            rung += 1;
            // une fois sur deux par l'anneau, l'autre tout de suite
            if round % 2 == 0 {
                unsafe { ring.push(&theirs.ring_sqe()) }.unwrap();
            } else {
                theirs.ring_now();
            }
        }
        // le SQE de réveil part même si la réponse est déjà là
        if !ring.sq_is_empty() && round % 4 == 0 {
            ring.submit().unwrap();
        }
        while expected < next {
            while let Some(v) = rx.pop() {
                assert_eq!(v, expected);
                expected += 1;
            }
            rx.release();
            if expected == next {
                break;
            }
            let wait = |r: &Ring| {
                slept += 1;
                r.enter(r.sq_len() as u32, 1, enter::GETEVENTS | enter::EXT_ARG, &mut WaitArgs::new(LOST, 0))
            };
            match sleeper.sleep(&mut ring, || rx.is_empty(), wait) {
                Ok(()) | Err(Errno::INTR) => {}
                Err(e) => panic!("tour {round}, {expected}/{next} : {e} (worker : {})", unsafe { (*echo_state).failed.load(Ordering::Acquire) }),
            }
            while let Some(c) = ring.next_cqe() {
                assert_eq!(c.user_data, BELL, "réveil en échec : {c:?}");
                sleeper.rang();
            }
        }
        if !ring.sq_is_empty() {
            ring.submit().unwrap();
        }
    }
    tx.push(STOP).unwrap();
    tx.publish();
    if theirs.must_ring() {
        theirs.ring_now();
    }
    thread::join(&tid);
    let e = unsafe { Box::from_raw(echo_state) };
    assert_eq!(e.failed.load(Ordering::Acquire), 0);
    assert!(rung > 0 && slept > 0, "le test doit passer par le sommeil : {rung} réveils, {slept} sommeils");
    std::eprintln!("{next} messages, {rung} réveils du worker, {slept} sommeils du métier");
}
