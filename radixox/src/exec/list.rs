//! Commandes List (ANALYSE_ART_UNIFIE.md §14) : réponses et erreurs de Redis.

#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::OxidArt;
use oxidart::lcommand::{End, LPosOpts, ListError};
use oxidart::value::RedisType;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::SharedFrame as Frame;

fn wrongtype(_: RedisType) -> Frame {
    Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
}

#[inline]
fn end(right: bool) -> End {
    if right { End::Right } else { End::Left }
}

pub fn cmd_lpush(art: &mut OxidArt, key: &[u8], vals: &[SharedByte], right: bool, exists: bool) -> Frame {
    match art.cmd_lpush(key, end(right), vals, exists) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lpop(art: &mut OxidArt, key: &[u8], right: bool, count: Option<u64>) -> Frame {
    let Some(count) = count else {
        return match art.cmd_lpop_one(key, end(right)) {
            Ok(v) => v.map_or(Frame::Null, Frame::BulkString),
            Err(t) => wrongtype(t),
        };
    };
    match art.cmd_lpop(key, end(right), count) {
        Ok(None) => Frame::NullArray,
        Ok(Some(v)) => Frame::Array(v.into_iter().map(Frame::BulkString).collect()),
        Err(t) => wrongtype(t),
    }
}

/// LPOP / RPOP avec un nombre, sous `maxmemory` : trop pour une réponse, rien n'est retiré.
pub fn lpop_reply(art: &mut OxidArt, key: &[u8], right: bool, count: u64, out: &mut Vec<u8>) {
    use super::slices::{Fits, Reply, buf_max, too_big, work_max};
    let (mut fits, mut n) = (Fits::default(), 0);
    if let Err(t) = art.lpop_lens(key, end(right), count, |len| {
        fits.add(len);
        n += 1;
    }) {
        return radixox_lib::shared_frame::extend_encode(out, &wrongtype(t));
    }
    if !fits.ok() || n * size_of::<SharedByte>() > work_max() {
        return too_big(out);
    }
    match art.cmd_lpop(key, end(right), count) {
        Ok(Some(v)) => {
            let mut reply = Reply::new(out, buf_max());
            reply.array(v.len());
            v.iter().for_each(|x| reply.value(x));
            reply.finish();
        }
        _ => out.extend_from_slice(b"*-1\r\n"),
    }
}

/// LPOS avec COUNT (0 : toutes les positions).
pub fn lpos_reply(art: &mut OxidArt, key: &[u8], val: &[u8], rank: i64, count: u64, maxlen: u64, out: &mut Vec<u8>) {
    use super::slices::{bounded, too_big, work_max};
    // `:4294967295\r\n` et la position : au-delà de ce nombre, refusé (une de plus le dit)
    let most = if bounded() { (work_max() / 32) as u64 } else { u64::MAX };
    let ask = if count == 0 { u64::MAX } else { count }.min(most.saturating_add(1));
    match art.cmd_lpos(key, val, LPosOpts { rank, count: Some(ask), maxlen }) {
        Ok(v) if v.len() as u64 > most => too_big(out),
        Ok(v) => {
            radixox_lib::shared_frame::encode_array_len(out, v.len());
            for i in v {
                out.push(b':');
                radixox_lib::shared_frame::write_usize(out, i as usize);
                out.extend_from_slice(b"\r\n");
            }
        }
        Err(t) => radixox_lib::shared_frame::extend_encode(out, &wrongtype(t)),
    }
}

pub fn cmd_llen(art: &mut OxidArt, key: &[u8]) -> Frame {
    match art.cmd_llen(key) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lrange(art: &mut OxidArt, key: &[u8], start: i64, stop: i64) -> Frame {
    match art.cmd_lrange(key, start, stop) {
        Ok(v) => Frame::Array(v.into_iter().map(Frame::BulkString).collect()),
        Err(t) => wrongtype(t),
    }
}

/// LRANGE encodé dans `out`, d'une seule lecture.
pub fn lrange_reply(art: &mut OxidArt, key: &[u8], start: i64, stop: i64, out: &mut Vec<u8>) {
    use radixox_lib::shared_frame::{encode_array_len, extend_encode};
    let (a, b) = match art.lrange_span(key, start, stop) {
        Ok(Some(span)) => span,
        Ok(None) => return encode_array_len(out, 0),
        Err(t) => return extend_encode(out, &wrongtype(t)),
    };
    let n = b - a + 1;
    let Some(mut reply) = super::slices::Reply::whole(out, n as usize) else { return };
    art.lrange_part(key, a, n, |v| {
        reply.value(v);
        !reply.over()
    });
    reply.finish_whole();
}

pub fn cmd_lindex(art: &mut OxidArt, key: &[u8], index: i64) -> Frame {
    match art.cmd_lindex(key, index) {
        Ok(v) => v.map_or(Frame::Null, Frame::BulkString),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lset(art: &mut OxidArt, key: &[u8], index: i64, val: SharedByte) -> Frame {
    match art.cmd_lset(key, index, val) {
        Ok(()) => Frame::SimpleString("OK"),
        Err(ListError::WrongType(t)) => wrongtype(t),
        Err(ListError::NoSuchKey) => Frame::Error("ERR no such key".into()),
        Err(ListError::OutOfRange) => Frame::Error("ERR index out of range".into()),
    }
}

pub fn cmd_linsert(art: &mut OxidArt, key: &[u8], after: bool, pivot: &[u8], val: SharedByte) -> Frame {
    match art.cmd_linsert(key, after, pivot, val) {
        Ok(n) => Frame::Integer(n),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lrem(art: &mut OxidArt, key: &[u8], count: i64, val: &[u8]) -> Frame {
    match art.cmd_lrem(key, count, val) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_ltrim(art: &mut OxidArt, key: &[u8], start: i64, stop: i64) -> Frame {
    match art.cmd_ltrim(key, start, stop) {
        Ok(()) => Frame::SimpleString("OK"),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lpos(art: &mut OxidArt, key: &[u8], val: &[u8], rank: i64, count: Option<u64>, maxlen: u64) -> Frame {
    match art.cmd_lpos(key, val, LPosOpts { rank, count, maxlen }) {
        Ok(v) if count.is_some() => Frame::Array(v.into_iter().map(|i| Frame::Integer(i as i64)).collect()),
        Ok(v) => v.first().map_or(Frame::Null, |&i| Frame::Integer(i as i64)),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_lmove(art: &mut OxidArt, src: &[u8], dst: &[u8], from_right: bool, to_right: bool) -> Frame {
    match art.cmd_lmove(src, dst, end(from_right), end(to_right)) {
        Ok(v) => v.map_or(Frame::Null, Frame::BulkString),
        Err(t) => wrongtype(t),
    }
}

/// BLPOP / BRPOP sans attente : la première clé non vide, `[clé, élément]` ; nul sinon
/// (l'appelant parque la connexion).
pub fn try_bpop(art: &mut OxidArt, keys: &[&[u8]], right: bool) -> Option<Frame> {
    for &k in keys {
        match art.cmd_lpop_one(k, end(right)) {
            Ok(Some(v)) => {
                return Some(Frame::Array(vec![Frame::BulkString(SharedByte::from_slice(k)), Frame::BulkString(v)]));
            }
            Ok(_) => {}
            Err(t) => return Some(wrongtype(t)),
        }
    }
    None
}

/// BLMOVE sans attente : l'élément déplacé ; `None` si la source est vide.
pub fn try_blmove(art: &mut OxidArt, src: &[u8], dst: &[u8], from_right: bool, to_right: bool) -> Option<Frame> {
    match art.cmd_lmove(src, dst, end(from_right), end(to_right)) {
        Ok(Some(v)) => Some(Frame::BulkString(v)),
        Ok(None) => None,
        Err(t) => Some(wrongtype(t)),
    }
}
