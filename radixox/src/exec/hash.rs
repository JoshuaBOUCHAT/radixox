#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::OxidArt;
use oxidart::error::TypeError;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::SharedFrame as Frame;

// ── Lectures encodées directement depuis le Hash (bloc compact ou valart) ────────────
// Ni `SharedByte` ni `Frame` : les champs et valeurs sont prêtés par l'arbre le temps
// d'écrire la réponse.

const WRONGTYPE: &[u8] = b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n";

pub fn hget_reply(art: &mut OxidArt, key: &[u8], field: &[u8], out: &mut Vec<u8>) {
    use radixox_lib::shared_frame::encode_bulk;
    match art.hash_ref(key) {
        Err(_) => out.extend_from_slice(WRONGTYPE),
        Ok(None) => out.extend_from_slice(b"$-1\r\n"),
        Ok(Some(h)) => match h.get(field) {
            None => out.extend_from_slice(b"$-1\r\n"),
            // grande valeur (valart) : déposée pour l'envoi sans copie
            Some(v) if v.len() >= super::big_reply() => {
                let v = h.get_owned(field).expect("champ présent");
                super::encode_reply(out, Frame::BulkString(v));
            }
            Some(v) => encode_bulk(out, v),
        },
    }
}

pub fn hmget_reply(art: &mut OxidArt, key: &[u8], fields: &[&[u8]], out: &mut Vec<u8>) {
    match art.hash_ref(key) {
        Err(_) => out.extend_from_slice(WRONGTYPE),
        Ok(h) => {
            let mut reply = super::slices::Reply::new(out, super::slices::buf_for(fields.len(), super::slices::ITEM_MAX));
            reply.array(fields.len());
            for f in fields {
                match h.as_ref().and_then(|h| h.get_val(f)) {
                    Some(v) => reply.field(v),
                    None => reply.raw(b"$-1\r\n"),
                }
                if reply.over() {
                    break;
                }
            }
            reply.finish();
        }
    }
}

/// HGETALL (`keys` et `vals`), HKEYS (`keys`), HVALS (`vals`).
pub fn hgetall_reply(art: &mut OxidArt, key: &[u8], keys: bool, vals: bool, out: &mut Vec<u8>) {
    use radixox_lib::shared_frame::{encode_array_len, encode_bulk};
    match art.hash_ref(key) {
        Err(_) => out.extend_from_slice(WRONGTYPE),
        Ok(None) => out.extend_from_slice(b"*0\r\n"),
        Ok(Some(h)) => {
            let n = h.len() as usize * (keys as usize + vals as usize);
            if super::defer_stream(n, || super::jobs::RangeJob::hash_stream(key, keys, vals, n)) {
                return;
            }
            if super::slices::bounded() {
                // d'un bloc si elle tient sans réserve, sinon en flux
                let mut reply = super::slices::Reply::new(out, 0);
                reply.array(n);
                h.for_each_val(|k, v| {
                    if keys {
                        reply.field(k);
                    }
                    if vals {
                        reply.field(v);
                    }
                });
                if !reply.finish_if_fits() {
                    super::force_stream(super::jobs::RangeJob::hash_stream(key, keys, vals, n));
                }
                return;
            }
            encode_array_len(out, n);
            h.for_each(|k, v| {
                if keys {
                    encode_bulk(out, k);
                }
                if vals {
                    encode_bulk(out, v);
                }
            });
        }
    }
}

pub fn cmd_hset(art: &mut OxidArt, key: &[u8], fields: &[(&[u8], &[u8])]) -> Frame {
    match art.cmd_hset(key, fields, None) {
        Ok(added) => Frame::Integer(added as i64),
        Err(TypeError::ValueNotSet) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
        Err(_) => Frame::Error("ERR internal error".into()),
    }
}

pub fn cmd_hget(art: &mut OxidArt, key: &[u8], field: &[u8]) -> Frame {
    match art.cmd_hget(key, field) {
        Ok(Some(val)) => Frame::BulkString(val),
        Ok(None) => Frame::Null,
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hgetall(art: &mut OxidArt, key: &[u8]) -> Frame {
    if let Ok(n) = art.cmd_hlen(key)
        && let n = n as usize * (true as usize + true as usize)
        && super::defer_stream(n, || super::jobs::RangeJob::hash_stream(key, true, true, n))
    {
        return Frame::Null;
    }
    match art.cmd_hgetall(key) {
        Ok(fields) => Frame::Array(fields.into_iter().map(Frame::BulkString).collect()),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hdel(art: &mut OxidArt, key: &[u8], fields: &[&[u8]]) -> Frame {
    match art.cmd_hdel(key, fields) {
        Ok(count) => Frame::Integer(count as i64),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hexists(art: &mut OxidArt, key: &[u8], field: &[u8]) -> Frame {
    match art.cmd_hexists(key, field) {
        Ok(exists) => Frame::Integer(if exists { 1 } else { 0 }),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hlen(art: &mut OxidArt, key: &[u8]) -> Frame {
    match art.cmd_hlen(key) {
        Ok(len) => Frame::Integer(len as i64),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hkeys(art: &mut OxidArt, key: &[u8]) -> Frame {
    if let Ok(n) = art.cmd_hlen(key)
        && let n = n as usize * (true as usize + false as usize)
        && super::defer_stream(n, || super::jobs::RangeJob::hash_stream(key, true, false, n))
    {
        return Frame::Null;
    }
    match art.cmd_hkeys(key) {
        Ok(keys) => Frame::Array(keys.into_iter().map(Frame::BulkString).collect()),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hvals(art: &mut OxidArt, key: &[u8]) -> Frame {
    if let Ok(n) = art.cmd_hlen(key)
        && let n = n as usize * (false as usize + true as usize)
        && super::defer_stream(n, || super::jobs::RangeJob::hash_stream(key, false, true, n))
    {
        return Frame::Null;
    }
    match art.cmd_hvals(key) {
        Ok(vals) => Frame::Array(vals.into_iter().map(Frame::BulkString).collect()),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hmget(art: &mut OxidArt, key: &[u8], fields: &[&[u8]]) -> Frame {
    match art.cmd_hmget(key, fields) {
        Ok(values) => Frame::Array(
            values
                .into_iter()
                .map(|v| match v {
                    Some(b) => Frame::BulkString(b),
                    None => Frame::Null,
                })
                .collect(),
        ),
        Err(_) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
    }
}

pub fn cmd_hincrby(art: &mut OxidArt, key: &[u8], field: &[u8], delta: i64) -> Frame {
    match art.cmd_hincrby(key, field, delta) {
        Ok(new_val) => Frame::Integer(new_val),
        Err(TypeError::NotAInt) => Frame::Error("ERR hash value is not an integer".into()),
        Err(TypeError::ValueNotSet) => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
        Err(TypeError::NotAFloat | TypeError::OutOfMemory) => Frame::Error("ERR internal error".into()),
    }
}

// ── Lot 1 (COMMANDS_PLAN.md §3) ──────────────────────────────────────────────

fn wrongtype() -> Frame {
    Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
}

pub fn cmd_hsetnx(art: &mut OxidArt, key: &[u8], field: &[u8], val: &[u8]) -> Frame {
    match art.cmd_hsetnx(key, field, val) {
        Ok(set) => Frame::Integer(set as i64),
        Err(_) => wrongtype(),
    }
}

pub fn cmd_hstrlen(art: &mut OxidArt, key: &[u8], field: &[u8]) -> Frame {
    match art.cmd_hstrlen(key, field) {
        Ok(n) => Frame::Integer(n as i64),
        Err(_) => wrongtype(),
    }
}

pub fn cmd_hincrbyfloat(art: &mut OxidArt, key: &[u8], field: &[u8], incr: &[u8]) -> Frame {
    use super::float::{FloatErr, add};
    // ordre de Redis : l'incrément (valide, fini), puis le type, puis la valeur du champ
    match add(Some(b"0"), incr) {
        Err(FloatErr::Incr) => return Frame::Error("ERR value is not a valid float".into()),
        Err(FloatErr::NanInf) => return Frame::Error("ERR value is NaN or Infinity".into()),
        _ => {}
    }
    let cur = match art.cmd_hget(key, field) {
        Err(_) => return wrongtype(),
        Ok(cur) => cur,
    };
    match add(cur.as_deref(), incr) {
        Ok(r) => {
            let r = SharedByte::from_slice(r);
            if art.cmd_hset(key, &[(SharedByte::from_slice(field), r.clone())], None).is_err() {
                return wrongtype();
            }
            Frame::BulkString(r)
        }
        Err(FloatErr::Value) => Frame::Error("ERR hash value is not a float".into()),
        Err(FloatErr::Incr) => Frame::Error("ERR value is not a valid float".into()),
        Err(FloatErr::NanInf) => Frame::Error("ERR increment would produce NaN or Infinity".into()),
    }
}

pub fn hrandfield_reply(art: &mut OxidArt, key: &[u8], count: Option<i64>, with_values: bool, out: &mut Vec<u8>) {
    let len = art.cmd_hlen(key).map(|n| n as usize).map_err(|_| ());
    let per = 1 + with_values as usize;
    let Some((mut reply, n)) = super::sset::rand_reply(len, count, per, out) else { return };
    let _ = art.hrandfield(key, n, |f, v| {
        reply.field(f);
        if with_values {
            reply.field(v);
        }
        !reply.over()
    });
    reply.finish();
}
