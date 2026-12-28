#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::OxidArt;
use radixox_lib::shared_frame::{encode_array_len, encode_bulk, extend_encode};

use super::slices::{self, Reply};
use oxidart::error::TypeError;
use oxidart::scommand::SPOPResult;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::SharedFrame as Frame;

pub fn cmd_sadd(art: &mut OxidArt, key: &[u8], members: &[SharedByte]) -> Frame {
    match art.cmd_sadd(key, members, None) {
        Ok(count) => Frame::Integer(count as i64),
        Err(TypeError::ValueNotSet) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
        Err(_) => Frame::Error("ERR internal error".into()),
    }
}

pub fn cmd_srem(art: &mut OxidArt, key: &[u8], members: &[&[u8]]) -> Frame {
    match art.cmd_srem(key, members) {
        Ok(count) => Frame::Integer(count as i64),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected set, got {})",
            redis_type.as_str()
        )),
    }
}

pub fn cmd_sismember(art: &mut OxidArt, key: &[u8], member: &[u8]) -> Frame {
    match art.cmd_sismember(key, member) {
        Ok(exists) => Frame::Integer(if exists { 1 } else { 0 }),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected set, got {})",
            redis_type.as_str()
        )),
    }
}

pub fn cmd_scard(art: &mut OxidArt, key: &[u8]) -> Frame {
    match art.cmd_scard(key) {
        Ok(count) => Frame::Integer(count as i64),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected set, got {})",
            redis_type.as_str()
        )),
    }
}

pub fn cmd_smembers(art: &mut OxidArt, key: &[u8]) -> Frame {
    match art.cmd_smembers(key) {
        Ok(members) => Frame::Array(members.into_iter().map(Frame::BulkString).collect()),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected set, got {})",
            redis_type.as_str()
        )),
    }
}

/// SMEMBERS encodé dans `out`, d'une seule lecture.
pub fn smembers_reply(art: &mut OxidArt, key: &[u8], out: &mut Vec<u8>) {
    let n = match art.cmd_scard(key) {
        Ok(n) => n as usize,
        // même erreur que la commande
        Err(_) => return radixox_lib::shared_frame::extend_encode(out, &cmd_smembers(art, key)),
    };
    let Some(mut reply) = super::slices::Reply::whole(out, n) else { return };
    let _ = art.smembers_with(key, |m| reply.value(m));
    reply.finish_whole();
}

pub fn cmd_spop(art: &mut OxidArt, key: &[u8], count: Option<u64>) -> Frame {
    let count_str = count.map(|n| n.to_string());
    let count_bytes = count_str.as_deref().map(str::as_bytes);
    match art.cmd_spop(key, count_bytes) {
        Ok(SPOPResult::Single(opt)) => match opt {
            Some(val) => Frame::BulkString(val),
            None => Frame::Null,
        },
        Ok(SPOPResult::Multiple(vec)) => {
            Frame::Array(vec.into_iter().map(Frame::BulkString).collect())
        }
        Err(TypeError::ValueNotSet) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
        Err(TypeError::NotAInt) => {
            Frame::Error("ERR value is not an integer or out of range".into())
        }
        Err(TypeError::NotAFloat | TypeError::OutOfMemory) => Frame::Error("ERR internal error".into()),
    }
}

// ── Lot 1 (COMMANDS_PLAN.md §3) ──────────────────────────────────────────────

fn wrongtype() -> Frame {
    Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
}

/// `:1\r\n`.
pub const FLAG: usize = 4;

pub fn smismember_reply(art: &mut OxidArt, key: &[u8], members: &[&[u8]], out: &mut Vec<u8>) {
    let start = out.len();
    let mut reply = Reply::new(out, slices::buf_for(members.len(), FLAG));
    reply.array(members.len());
    match art.smismember(key, members, |b| reply.raw(if b { b":1\r\n" } else { b":0\r\n" })) {
        Ok(()) => reply.finish(),
        // rien n'a été rendu : l'en-tête seul est à reprendre
        Err(_) => {
            out.truncate(start);
            extend_encode(out, &wrongtype());
        }
    }
}

/// Début commun de SRANDMEMBER / HRANDFIELD / ZRANDMEMBER : réponse ouverte (en-tête écrit)
/// et nombre à tirer, ou `None` si la réponse est déjà faite. `len` : éléments de la clé
/// (`Err` : mauvais type) ; `per` : bulk strings par élément.
pub fn rand_reply<'o>(len: Result<usize, ()>, count: Option<i64>, per: usize, out: &'o mut Vec<u8>) -> Option<(Reply<'o>, i64)> {
    let len = match len {
        Ok(n) => n,
        Err(()) => {
            extend_encode(out, &wrongtype());
            return None;
        }
    };
    let Some(count) = count else {
        if len == 0 {
            out.extend_from_slice(b"$-1\r\n");
            return None;
        }
        return Some((Reply::new(out, 0), 1));
    };
    if len > 0 && count < -radixox_lib::cmd::MAX_RAND_REPEAT {
        extend_encode(out, &Frame::Error("ERR value is out of range".into()));
        return None;
    }
    let n = if count < 0 { count.unsigned_abs() as usize } else { (count as u64).min(len as u64) as usize };
    let n = if len == 0 { 0 } else { n };
    // tirer sans doublon prend aussi un octet par élément
    if slices::bounded() && n * per * slices::ITEM_MIN > slices::buf_max() {
        slices::too_big(out);
        return None;
    }
    let mut reply = Reply::new(out, slices::buf_max());
    reply.array(n * per);
    if n == 0 {
        reply.finish();
        return None;
    }
    Some((reply, count))
}

pub fn srandmember_reply(art: &mut OxidArt, key: &[u8], count: Option<i64>, out: &mut Vec<u8>) {
    let len = art.cmd_scard(key).map(|n| n as usize).map_err(|_| ());
    let Some((mut reply, n)) = rand_reply(len, count, 1, out) else { return };
    let _ = art.srandmember(key, n, |m| {
        reply.value(m);
        !reply.over()
    });
    reply.finish();
}

/// SPOP avec un nombre, sous `maxmemory` : la réponse va dans `out` (le journal y lit les
/// membres). Trop grosse : les membres déjà pris sont remis, comme si rien n'avait eu lieu.
pub fn spop_reply(art: &mut OxidArt, key: &[u8], count: u64, out: &mut Vec<u8>) {
    // réponse, puis `SREM` du journal et la liste de ses membres
    match art.cmd_spop_max(key, count, slices::work_max() / 2) {
        Ok(Some(v)) => {
            encode_array_len(out, v.len());
            v.iter().for_each(|m| encode_bulk(out, m));
        }
        Ok(None) => slices::too_big(out),
        Err(_) => extend_encode(out, &wrongtype()),
    }
}

pub fn cmd_smove(art: &mut OxidArt, src: &[u8], dst: &[u8], member: SharedByte) -> Frame {
    match art.cmd_smove(src, dst, member) {
        Ok(moved) => Frame::Integer(moved as i64),
        Err(_) => wrongtype(),
    }
}
