#[allow(unused_imports)]
use crate::prelude::*;

use oxidart::OxidArt;
use oxidart::error::TypeError;
use oxidart::zcommand::ZAddReply;
use radixox_lib::cmd::{ZAddFlags, ZRangeBy};
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::SharedFrame as Frame;

pub fn cmd_zadd(art: &mut OxidArt, key: &[u8], flags: ZAddFlags, score_members: &[(f64, &[u8])]) -> Frame {
    // cmd_zadd peut créer le nœud zset : oxidart exige une clé possédée ici.
    match art.cmd_zadd_opts(SharedByte::from_slice(key), flags, score_members, None) {
        Ok(ZAddReply::Count(n)) => Frame::Integer(n as i64),
        Ok(ZAddReply::Score(Some(s))) => score_bulk(s),
        Ok(ZAddReply::Score(None)) => Frame::Null,
        Err(TypeError::NotAFloat) if flags.incr => Frame::Error("ERR resulting score is not a number (NaN)".into()),
        Err(e) => type_error(e),
    }
}

pub fn cmd_zcard(art: &mut OxidArt, key: &[u8]) -> Frame {
    match art.cmd_zcard(key) {
        Ok(count) => Frame::Integer(count as i64),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected zset, got {})",
            redis_type.as_str()
        )),
    }
}

pub fn cmd_zrange(
    art: &mut OxidArt,
    key: &[u8],
    range: ZRangeBy<'_>,
    rev: bool,
    limit: Option<(i64, i64)>,
    with_scores: bool,
) -> Frame {
    let (lo, hi) = match art.zrange_ranks(key, range, rev, limit) {
        Ok(Some(r)) => r,
        Ok(None) => return Frame::Array(Vec::new()),
        Err(t) => return wrongtype(t),
    };
    // grande plage : par tranches (le cœur parque la connexion)
    if hi - lo >= super::jobs::range_job_min() {
        super::defer(super::jobs::RangeJob::zset(key, lo, hi, rev, with_scores));
        return Frame::Null;
    }
    match art.zrange_at(key, lo, hi, rev, with_scores) {
        Ok(result) => Frame::Array(result.into_iter().map(Frame::BulkString).collect()),
        Err(t) => wrongtype(t),
    }
}

/// ZRANGE et variantes, réponse encodée dans `out` : membres lus sur place, scores écrits
/// sur la pile (ni `SharedByte` ni `Frame` par entrée). Grande plage : rien d'écrit, job
/// laissé au cœur comme [`cmd_zrange`].
pub fn zrange_reply(
    art: &mut OxidArt,
    key: &[u8],
    range: ZRangeBy<'_>,
    rev: bool,
    limit: Option<(i64, i64)>,
    with_scores: bool,
    out: &mut Vec<u8>,
) {
    use radixox_lib::shared_frame::{encode_array_len, extend_encode};
    let (lo, hi) = match art.zrange_ranks(key, range, rev, limit) {
        Ok(Some(r)) => r,
        Ok(None) => return encode_array_len(out, 0),
        Err(t) => return extend_encode(out, &wrongtype(t)),
    };
    if hi - lo >= super::jobs::range_job_min() {
        super::defer(super::jobs::RangeJob::zset(key, lo, hi, rev, with_scores));
        return;
    }
    let n = (hi - lo) * if with_scores { 2 } else { 1 };
    if super::slices::bounded() && hi > lo {
        // d'un bloc si elle tient sans réserve, sinon en flux
        let mut reply = super::slices::Reply::new(out, 0);
        reply.array(n);
        art.zrange_part(key, if rev { hi - 1 } else { lo }, hi - lo, rev, with_scores, &mut reply);
        if !reply.finish_if_fits() {
            super::defer(super::jobs::RangeJob::zset(key, lo, hi, rev, with_scores));
        }
        return;
    }
    encode_array_len(out, n);
    if hi > lo {
        art.zrange_part(key, if rev { hi - 1 } else { lo }, hi - lo, rev, with_scores, oxidart::zset::RespEmit(out));
    }
}

pub fn cmd_zscore(art: &mut OxidArt, key: &[u8], member: &[u8]) -> Frame {
    match art.cmd_zscore(key, member) {
        Ok(Some(score)) => score_bulk(score),
        Ok(None) => Frame::Null,
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected zset, got {})",
            redis_type.as_str()
        )),
    }
}

/// Réponses à un score encodées directement dans `out` (`push_score_bulk`) : ni
/// `SharedByte` alloué pour le texte du score, ni `Frame`.
pub fn zscore_reply(art: &mut OxidArt, key: &[u8], member: &[u8], out: &mut Vec<u8>) {
    use radixox_lib::shared_frame::extend_encode;
    match art.cmd_zscore(key, member) {
        Ok(Some(s)) => oxidart::zset::push_score_bulk(out, s),
        Ok(None) => out.extend_from_slice(b"$-1\r\n"),
        Err(t) => extend_encode(out, &wrongtype(t)),
    }
}

pub fn zincrby_reply(art: &mut OxidArt, key: &[u8], delta: f64, member: &[u8], out: &mut Vec<u8>) {
    use radixox_lib::shared_frame::extend_encode;
    match art.cmd_zincrby(SharedByte::from_slice(key), delta, member) {
        Ok(s) => oxidart::zset::push_score_bulk(out, s),
        Err(TypeError::NotAFloat) => extend_encode(out, &Frame::Error("ERR resulting score is not a number (NaN)".into())),
        Err(e) => extend_encode(out, &type_error(e)),
    }
}

/// Un score en bulk string, au plus.
pub const SCORE_MAX: usize = 40;

pub fn zmscore_reply(art: &mut OxidArt, key: &[u8], members: &[&[u8]], out: &mut Vec<u8>) {
    let start = out.len();
    let mut reply = super::slices::Reply::new(out, super::slices::buf_for(members.len(), SCORE_MAX));
    reply.array(members.len());
    match art.zmscore(key, members, |s| match s {
        Some(s) => reply.score(s),
        None => reply.raw(b"$-1\r\n"),
    }) {
        Ok(()) => reply.finish(),
        // rien n'a été rendu : l'en-tête seul est à reprendre
        Err(t) => {
            out.truncate(start);
            radixox_lib::shared_frame::extend_encode(out, &wrongtype(t));
        }
    }
}

pub fn cmd_zrem(art: &mut OxidArt, key: &[u8], members: &[&[u8]]) -> Frame {
    match art.cmd_zrem(key, members) {
        Ok(removed) => Frame::Integer(removed as i64),
        Err(redis_type) => Frame::Error(format!(
            "WRONGTYPE Operation against a key holding the wrong kind of value (expected zset, got {})",
            redis_type.as_str()
        )),
    }
}

pub fn cmd_zincrby(art: &mut OxidArt, key: &[u8], delta: f64, member: &[u8]) -> Frame {
    // cmd_zincrby peut créer le nœud zset : oxidart exige une clé possédée ici.
    match art.cmd_zincrby(SharedByte::from_slice(key), delta, member) {
        Ok(new_score) => score_bulk(new_score),
        Err(TypeError::NotAFloat) => Frame::Error("ERR resulting score is not a number (NaN)".into()),
        Err(e) => type_error(e),
    }
}

fn type_error(e: TypeError) -> Frame {
    match e {
        TypeError::ValueNotSet => {
            Frame::Error("WRONGTYPE Operation against a key holding the wrong kind of value".into())
        }
        TypeError::NotAFloat => Frame::Error("ERR value is not a valid float".into()),
        TypeError::OutOfMemory => Frame::Error("OOM handle table full (RADIXOX_HANDLES_MAX)".into()),
        TypeError::NotAInt => Frame::Error("ERR internal error".into()),
    }
}

fn wrongtype(t: oxidart::value::RedisType) -> Frame {
    Frame::Error(format!(
        "WRONGTYPE Operation against a key holding the wrong kind of value (expected zset, got {})",
        t.as_str()
    ))
}

fn score_bulk(s: f64) -> Frame {
    Frame::BulkString(oxidart::zset::format_score(s))
}

/// `[membre, score, …]` à plat (RESP2).
fn pairs(v: Vec<(SharedByte, f64)>, with_scores: bool) -> Frame {
    let mut out = Vec::with_capacity(v.len() * (1 + with_scores as usize));
    for (m, s) in v {
        out.push(Frame::BulkString(m));
        if with_scores {
            out.push(score_bulk(s));
        }
    }
    Frame::Array(out)
}

pub fn cmd_zrank(art: &mut OxidArt, key: &[u8], member: &[u8], rev: bool, with_score: bool) -> Frame {
    match art.cmd_zrank(key, member, rev) {
        Ok(Some((r, s))) if with_score => Frame::Array(vec![Frame::Integer(r as i64), score_bulk(s)]),
        Ok(Some((r, _))) => Frame::Integer(r as i64),
        Ok(None) => Frame::Null,
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_zcount(art: &mut OxidArt, key: &[u8], range: ZRangeBy<'_>) -> Frame {
    match art.cmd_zcount(key, range) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

/// Sans count : `[membre, score]` (vide si absent) ; avec : à plat.
pub fn cmd_zpop(art: &mut OxidArt, key: &[u8], max: bool, count: Option<u64>) -> Frame {
    match art.cmd_zpop(key, max, count.unwrap_or(1)) {
        Ok(v) => pairs(v, true),
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_zremrange(art: &mut OxidArt, key: &[u8], range: ZRangeBy<'_>) -> Frame {
    match art.cmd_zremrange(key, range) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

/// Sans count : un membre (nul si absent) ; avec : tableau (vide si absent).
pub fn zrandmember_reply(art: &mut OxidArt, key: &[u8], count: Option<i64>, with_scores: bool, out: &mut Vec<u8>) {
    // les scores ne sont rendus qu'avec un count
    let with_scores = with_scores && count.is_some();
    let len = art.cmd_zcard(key).map(|n| n as usize).map_err(|_| ());
    let Some((mut reply, n)) = super::sset::rand_reply(len, count, 1 + with_scores as usize, out) else { return };
    let _ = art.zrandmember(key, n, |m, s| {
        reply.bulk(m);
        if with_scores {
            reply.score(s);
        }
        !reply.over()
    });
    reply.finish();
}

/// ZPOPMIN / ZPOPMAX avec un nombre, sous `maxmemory` : trop pour une réponse, rien n'est
/// retiré.
pub fn zpop_reply(art: &mut OxidArt, key: &[u8], max: bool, count: u64, out: &mut Vec<u8>) {
    use super::slices::{Reply, buf_max, too_big, work_max};
    match art.zpop_bytes(key, max, count) {
        // copie de chaque membre, puis la réponse
        Ok((bytes, n)) if bytes + n * (SCORE_MAX + 24) > work_max() => return too_big(out),
        Ok(_) => {}
        Err(t) => return radixox_lib::shared_frame::extend_encode(out, &wrongtype(t)),
    }
    let v = art.cmd_zpop(key, max, count).unwrap_or_default();
    let mut reply = Reply::new(out, buf_max());
    reply.array(2 * v.len());
    for (m, s) in &v {
        reply.bulk(m);
        reply.score(*s);
    }
    reply.finish();
}

/// BZPOPMIN / BZPOPMAX sans attente : la première clé non vide, `[clé, membre, score]` ;
/// `None` sinon (l'appelant parque la connexion).
pub fn try_bzpop(art: &mut OxidArt, keys: &[&[u8]], max: bool) -> Option<Frame> {
    for &k in keys {
        match art.cmd_zpop(k, max, 1) {
            Ok(mut v) if !v.is_empty() => {
                let (m, s) = v.pop().unwrap();
                return Some(Frame::Array(vec![Frame::BulkString(SharedByte::from_slice(k)), Frame::BulkString(m), score_bulk(s)]));
            }
            Ok(_) => {}
            Err(t) => return Some(wrongtype(t)),
        }
    }
    None
}

pub fn cmd_zsetop(
    art: &mut OxidArt,
    op: radixox_lib::cmd::ZOp,
    dest: Option<&[u8]>,
    keys: &[&[u8]],
    weights: &[f64],
    agg: radixox_lib::cmd::ZAggregate,
    with_scores: bool,
) -> Frame {
    if let Some(dest) = dest {
        return match art.cmd_zsetop_store(dest, op, keys, weights, agg) {
            Ok(n) => Frame::Integer(n as i64),
            Err(e) => type_error(e),
        };
    }
    match art.cmd_zsetop(op, keys, weights, agg) {
        Ok(v) => {
            let mut out = Vec::with_capacity(v.len() * if with_scores { 2 } else { 1 });
            for (s, m) in v {
                out.push(Frame::BulkString(m));
                if with_scores {
                    out.push(score_bulk(s));
                }
            }
            Frame::Array(out)
        }
        Err(t) => wrongtype(t),
    }
}

pub fn cmd_zintercard(art: &mut OxidArt, keys: &[&[u8]], limit: u64) -> Frame {
    match art.cmd_zintercard(keys, limit) {
        Ok(n) => Frame::Integer(n as i64),
        Err(t) => wrongtype(t),
    }
}

/// ZUNION / ZINTER / ZDIFF : réponse encodée directement depuis les membres empruntés.
pub fn zsetop_reply(
    art: &mut OxidArt,
    op: radixox_lib::cmd::ZOp,
    keys: &[&[u8]],
    weights: &[f64],
    agg: radixox_lib::cmd::ZAggregate,
    with_scores: bool,
    out: &mut Vec<u8>,
) {
    use super::slices::{Reply, bounded, buf_max, too_big, work_max};
    use radixox_lib::shared_frame::extend_encode;
    if bounded() && art.zsetop_bytes(op, keys).is_ok_and(|n| n > work_max()) {
        return too_big(out);
    }
    let r = art.zsetop_with(op, keys, weights, agg, |res| {
        let mut reply = Reply::new(out, buf_max());
        reply.array(res.len() * if with_scores { 2 } else { 1 });
        for &(s, m) in res {
            reply.bulk(m);
            if with_scores {
                reply.score(s);
            }
            if reply.over() {
                break;
            }
        }
        reply.finish();
    });
    if let Err(t) = r {
        extend_encode(out, &wrongtype(t));
    }
}
