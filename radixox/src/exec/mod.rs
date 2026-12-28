//! Exécution des commandes, indépendante du runtime réseau : commandes sync
//! sur l'arbre, encodage des réponses construites sans `Frame`, état d'une
//! connexion cliente (AUTH, CLIENT, HELLO), curseurs SCAN, jobs, persistance.
//! Utilisé par le cœur de la boucle io_uring (`radixox::uring`).

#[allow(unused_imports)]
use crate::prelude::*;

pub mod aof;
pub mod auth;
pub mod autosave;
pub mod bgsave;
pub(crate) mod bitset;
mod float;
pub mod fs_task;
pub mod client;
pub mod jobs;
pub mod journal;
pub mod list;
pub mod maxmem;
pub mod merge;
pub mod persist;
mod hash;
pub mod scan;
pub mod slices;
mod sset;
pub mod string;
mod zset;

pub use hash::{
    cmd_hdel, cmd_hexists, cmd_hget, cmd_hgetall, cmd_hincrby, cmd_hkeys, cmd_hlen, cmd_hmget,
    cmd_hset, cmd_hvals,
};
pub use sset::{cmd_sadd, cmd_scard, cmd_sismember, cmd_smembers, cmd_spop, cmd_srem};
pub use zset::try_bzpop;
pub use zset::{
    cmd_zadd, cmd_zcard, cmd_zcount, cmd_zincrby, cmd_zpop, cmd_zrange, cmd_zrank, cmd_zrem,
    cmd_zremrange, cmd_zscore,
};

use core::cell::Cell;

use oxidart::OxidArt;
use radixox_lib::cmd::Cmd;
use radixox_lib::shared_byte::SharedByte;
use radixox_lib::shared_frame::SharedFrame as Frame;

use crate::mono::Mono;

use string::{
    cmd_dbsize, cmd_decr, cmd_decrby, cmd_del, cmd_exists, cmd_expire, cmd_get, cmd_get_hinted,
    cmd_incr, cmd_incrby, cmd_incrby_hinted, cmd_mset, cmd_persist, cmd_pttl, cmd_set,
    cmd_set_hinted, cmd_setnx, cmd_setnx_hinted, cmd_ttl, cmd_ttl_hinted, cmd_type,
    cmd_type_hinted,
};

/// À partir de cette taille, une réponse faite d'une seule valeur ne passe pas par le tampon
/// de sortie : seul son en-tête `$len\r\n` y est écrit, la valeur part ensuite directement
/// depuis l'arbre (clone du `SharedByte`, sans copie), RUNTIME_ARCH.md §6.2 quater.
pub const BIG_REPLY: usize = 1 << 20;
/// Sous `maxmemory` : une valeur partagée est déjà au registre, l'envoyer sans copie ne
/// coûte rien ; ce seuil borne la plus grosse réponse recopiée (réserve de sortie,
/// MEMORY_ARCH.md §10.6).
pub const BIG_REPLY_MAXMEM: usize = 16 << 10;
/// Avec des workers d'I/O : c'est le worker qui paie l'envoi en plusieurs morceaux, plus cher
/// au noyau qu'un `send` ; il ne reste au métier que la copie à éviter. Mesuré (RUNTIME_ARCH.md
/// §6.6) : équilibre à 1 Kio pour le métier, gain net à 2 ; sans workers, vers 4.
pub const BIG_REPLY_IO: usize = 1 << 10;
static BIG_REPLY_MIN: Mono<Cell<usize>> = Mono::new(Cell::new(BIG_REPLY));
static IO_WORKERS: Mono<Cell<bool>> = Mono::new(Cell::new(false));

static STRICT: Mono<Cell<bool>> = Mono::new(Cell::new(false));

/// Sortie stricte (`maxmemory` posé, MEMORY_ARCH.md §10.6) : grandes valeurs sans copie
/// dès [`BIG_REPLY_MAXMEM`], réponses bornées.
pub fn set_strict(on: bool) {
    STRICT.set(on);
    if on {
        radixox_lib::pool::no_huge_pages();
    }
    set_big_reply();
}

/// Les envois sont faits par des workers d'I/O : grandes valeurs dès [`BIG_REPLY_IO`].
pub fn set_io_workers(on: bool) {
    IO_WORKERS.set(on);
    set_big_reply();
}

/// Avec des workers d'I/O, pour une réponse à un client : une valeur dès [`BIG_REPLY_IO`]
/// part de l'arbre, seule ou parmi d'autres (`slices::Reply`).
#[inline(always)]
fn by_ref() -> bool {
    IO_WORKERS.get() && tail_on()
}

fn set_big_reply() {
    BIG_REPLY_MIN.set(match (IO_WORKERS.get(), STRICT.get()) {
        (true, _) => BIG_REPLY_IO,
        (false, true) => BIG_REPLY_MAXMEM,
        (false, false) => BIG_REPLY,
    });
}

#[inline(always)]
pub fn strict() -> bool {
    STRICT.get()
}

#[inline(always)]
pub fn big_reply() -> usize {
    BIG_REPLY_MIN.get()
}

/// Fin de réponse à mettre en file après ce que la commande a écrit dans `out`.
pub enum Tail {
    /// `out` finit par l'en-tête `$len` de cette valeur ; `\r\n` à écrire après elle.
    Value(SharedByte),
    /// Pareil, pour `len` octets à partir de `from` (GETRANGE).
    Part { val: SharedByte, from: usize, len: usize },
    /// Réponse entière, en tranches : rien dans `out`.
    Slices(Box<slices::Slices>),
    /// Réponse entière, à partir de cette position du tampon (KEYS).
    Big(radixox_lib::big_buf::BigBuf, usize),
}

impl Tail {
    /// Valeur entière (le journal la relit : GETDEL, GETSET).
    pub fn value(&self) -> Option<&SharedByte> {
        match self {
            Tail::Value(v) => Some(v),
            _ => None,
        }
    }
}

#[inline(always)]
fn tail_on() -> bool {
    BIG_TAIL_ON.get()
}

fn put_tail(t: Tail) {
    BIG_TAIL.set(Some(t));
}

/// Fin de réponse laissée par la dernière commande, à envoyer après `out`.
static BIG_TAIL: Mono<Cell<Option<Tail>>> = Mono::new(Cell::new(None));
/// Le dépôt n'est actif qu'autour des exécutions du cœur ([`with_big_tail`]) : les
/// autres appelants (rejeu du journal, oracle des tests) veulent la réponse entière.
static BIG_TAIL_ON: Mono<Cell<bool>> = Mono::new(Cell::new(false));

/// `f` avec le dépôt des grandes valeurs actif ; rend aussi la valeur déposée, à envoyer
/// après ce que `f` a écrit.
#[inline(always)]
pub fn with_big_tail<R>(f: impl FnOnce() -> R) -> (R, Option<Tail>) {
    BIG_TAIL_ON.set(true);
    let r = f();
    BIG_TAIL_ON.set(false);
    (r, BIG_TAIL.take())
}

/// Encode la réponse ; une grande valeur seule est déposée au lieu d'être recopiée.
#[inline(always)]
fn encode_reply(out: &mut Vec<u8>, frame: Frame) {
    match frame {
        Frame::BulkString(b) if b.len() >= big_reply() && BIG_TAIL_ON.get() => {
            out.push(b'$');
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            put_tail(Tail::Value(b));
        }
        frame => radixox_lib::shared_frame::extend_encode(out, &frame),
    }
}

// ── Exécution vers le tampon de sortie ──────────────────────────────────────

/// Commande dont l'exécution dépend du runtime réseau (fermeture, Pub/Sub,
/// jobs, fichiers) : rendue à l'appelant par [`execute_into`].
pub enum Executed<'a> {
    Done,
    Runtime(Cmd<'a>),
}

/// Exécute `cmd` et écrit sa réponse dans `out`, ou la rend à l'appelant si
/// elle dépend du runtime (`QUIT`, `SUBSCRIBE`, `UNSUBSCRIBE`, `PUBLISH`,
/// `KEYS`, `UNLINK`, `FLUSHDB`, `BGSAVE`, `SAVE`, `LASTSAVE`, `INFO`). Contrôle
/// d'AUTH compris.
pub fn execute_into<'a>(
    cmd: Cmd<'a>,
    art: &mut OxidArt,
    client: &mut client::Client,
    out: &mut Vec<u8>,
) -> Executed<'a> {
    use radixox_lib::shared_frame::extend_encode;
    if matches!(cmd, Cmd::Empty) {
        return Executed::Done;
    }
    if !client.authed && !cmd.allowed_unauthenticated() {
        extend_encode(out, &auth::noauth());
        return Executed::Done;
    }
    let frame = match cmd {
        Cmd::Quit
        | Cmd::Subscribe(_)
        | Cmd::Unsubscribe(_)
        | Cmd::Publish { .. }
        | Cmd::PSubscribe(_)
        | Cmd::PUnsubscribe(_)
        | Cmd::Pubsub(_)
        | Cmd::Unlink(_)
        | Cmd::FlushDb
        | Cmd::BgSave
        | Cmd::BgSaveReserve(_)
        | Cmd::Config(_)
        | Cmd::BgRewriteAof
        | Cmd::Save
        | Cmd::LastSave
        | Cmd::DebugDigest(_)
        | Cmd::Replicate(_)
        | Cmd::ReplicaOf(_)
        | Cmd::RxHello(_)
        | Cmd::RxLoad(_)
        | Cmd::RxBlock(_)
        | Cmd::RxTick(_)
        | Cmd::Wait { .. }
        | Cmd::BPop { .. }
        | Cmd::BLMove { .. }
        | Cmd::BZPop { .. }
        | Cmd::Shutdown { .. }
        | Cmd::Info => return Executed::Runtime(cmd),
        Cmd::Ping(msg) => resp_pong(msg),
        Cmd::Auth { user, pass } => auth::cmd_auth(user, pass, &mut client.authed),
        Cmd::Hello(args) => client::cmd_hello(&args, client),
        Cmd::Client(args) => client::cmd_client(&args, client),
        Cmd::Command(args) => client::cmd_command(&args),
        Cmd::Echo(msg) => Frame::BulkString(SharedByte::from_slice(msg)),
        // Un processus = une base (ARCHITECTURE.md §1) : comme Redis avec
        // `databases 1`.
        Cmd::Select(0) => resp_ok(),
        Cmd::Select(_) => Frame::Error("ERR DB index is out of range".into()),
        Cmd::HMSet { key, fields } => match cmd_hset(art, key, &fields) {
            // HMSET répond +OK (jedis attend un status, pas un entier).
            err @ Frame::Error(_) => err,
            _ => resp_ok(),
        },
        Cmd::MGet(keys) => {
            // Descentes entrelacées + valeurs par référence, encodées pendant
            // l'emprunt (ni clone ni Vec<Frame>) ; expirées croisées purgées après.
            let mut expired = Vec::new();
            {
                let vals = art.mget_ref(&keys, &mut expired);
                mget_reply(out, &vals);
            }
            if !expired.is_empty() {
                art.purge_expired(&keys, &expired);
            }
            return Executed::Done;
        }
        Cmd::KRange { prefix, from, count, rev } => {
            // Valeurs par référence (pas de clone/refcount), préchargées au parcours.
            let bytes = if slices::bounded() { slices::work_max() } else { usize::MAX };
            match art.krange_max(prefix, from, count, rev, bytes) {
                Some(range) => encode_krange(out, &range),
                None => slices::too_big(out),
            }
            return Executed::Done;
        }
        Cmd::Scan { cursor, pattern, count, ty } => {
            match scan::cmd_scan(art, client.id, cursor, pattern, count, ty) {
                Ok((next, page)) => encode_scan(out, next, &page),
                Err(e) => extend_encode(out, &e),
            }
            return Executed::Done;
        }
        Cmd::ZSetOp { op, dest: None, keys, weights, agg, with_scores } => {
            zset::zsetop_reply(art, op, &keys, &weights, agg, with_scores, out);
            return Executed::Done;
        }
        Cmd::ZRange { key, range, rev, limit, with_scores } => {
            zset::zrange_reply(art, key, range, rev, limit, with_scores, out);
            return Executed::Done;
        }
        Cmd::HGet { key, field } => {
            hash::hget_reply(art, key, field, out);
            return Executed::Done;
        }
        Cmd::GetRange { key, start, end } => {
            string::getrange_reply(art, key, start, end, out);
            return Executed::Done;
        }
        Cmd::HMGet { key, fields } => {
            hash::hmget_reply(art, key, &fields, out);
            return Executed::Done;
        }
        Cmd::Keys(pattern) => {
            jobs::keys_reply(art, &pattern, out);
            return Executed::Done;
        }
        Cmd::LRange { key, start, stop } => {
            list::lrange_reply(art, key, start, stop, out);
            return Executed::Done;
        }
        Cmd::SMembers(key) => {
            sset::smembers_reply(art, key, out);
            return Executed::Done;
        }
        Cmd::HGetAll(key) => {
            hash::hgetall_reply(art, key, true, true, out);
            return Executed::Done;
        }
        Cmd::HKeys(key) => {
            hash::hgetall_reply(art, key, true, false, out);
            return Executed::Done;
        }
        Cmd::HVals(key) => {
            hash::hgetall_reply(art, key, false, true, out);
            return Executed::Done;
        }
        Cmd::ZScore { key, member } => {
            zset::zscore_reply(art, key, member, out);
            return Executed::Done;
        }
        Cmd::ZMScore { key, members } => {
            zset::zmscore_reply(art, key, &members, out);
            return Executed::Done;
        }
        Cmd::ZIncrBy { key, delta, member } => {
            zset::zincrby_reply(art, key, delta, member, out);
            return Executed::Done;
        }
        Cmd::ZScan { key, cursor, opts } => {
            scan::cmd_zscan(art, client.id, key, cursor, opts, out);
            return Executed::Done;
        }
        Cmd::SScan { key, cursor, opts } => {
            scan::cmd_sscan(art, client.id, key, cursor, opts, out);
            return Executed::Done;
        }
        Cmd::HScan { key, cursor, opts } => {
            scan::cmd_hscan(art, client.id, key, cursor, opts, out);
            return Executed::Done;
        }
        Cmd::SRandMember { key, count } => {
            sset::srandmember_reply(art, key, count, out);
            return Executed::Done;
        }
        Cmd::HRandField { key, count, with_values } => {
            hash::hrandfield_reply(art, key, count, with_values, out);
            return Executed::Done;
        }
        Cmd::ZRandMember { key, count, with_scores } => {
            zset::zrandmember_reply(art, key, count, with_scores, out);
            return Executed::Done;
        }
        Cmd::SMIsMember { key, members } => {
            sset::smismember_reply(art, key, &members, out);
            return Executed::Done;
        }
        Cmd::LPos { key, val, rank, count: Some(count), maxlen } => {
            list::lpos_reply(art, key, val, rank, count, maxlen, out);
            return Executed::Done;
        }
        // retraits multiples : refusés avant de rien retirer
        Cmd::LPop { key, right, count: Some(count) } if slices::bounded() => {
            list::lpop_reply(art, key, right, count, out);
            return Executed::Done;
        }
        Cmd::ZPop { key, max, count: Some(count) } if slices::bounded() => {
            zset::zpop_reply(art, key, max, count, out);
            return Executed::Done;
        }
        Cmd::SPop { key, count: Some(count) } if slices::bounded() => {
            sset::spop_reply(art, key, count, out);
            return Executed::Done;
        }
        Cmd::Invalid { name, err } => Frame::Error(err.message(name)),
        cmd => execute_sync(cmd, art),
    };
    encode_reply(out, frame);
    Executed::Done
}

// ── Commandes avec indice (moteur AMAC, RUNTIME_ARCH.md §8bis) ───────────────

/// Clés d'une commande que [`execute_hinted`] sait exécuter, passées à
/// `push` dans l'ordre (`false`, rien passé : pas une telle commande). Son
/// effet sur l'arbre ne passe que par les primitives de la fenêtre AMAC
/// d'oxidart (`prefetch_batch.rs`).
pub fn hint_keys<'a>(cmd: &Cmd<'a>, mut push: impl FnMut(&'a [u8])) -> bool {
    match cmd {
        Cmd::Get(k)
        | Cmd::Type(k)
        | Cmd::Ttl(k)
        | Cmd::Pttl(k)
        | Cmd::Persist(k)
        | Cmd::Incr(k)
        | Cmd::Decr(k)
        | Cmd::Set { key: k, .. }
        | Cmd::SetNx { key: k, .. }
        | Cmd::Expire { key: k, .. }
        | Cmd::IncrBy { key: k, .. }
        | Cmd::DecrBy { key: k, .. } => push(k),
        // par `OxidArt::with_hint` (le conteneur ; le champ, par sa propre
        // descente valart)
        Cmd::HGetAll(k)
        | Cmd::HLen(k)
        | Cmd::HKeys(k)
        | Cmd::HVals(k)
        | Cmd::SCard(k)
        | Cmd::SMembers(k)
        | Cmd::ZCard(k)
        | Cmd::HSet { key: k, .. }
        | Cmd::HGet { key: k, .. }
        | Cmd::HDel { key: k, .. }
        | Cmd::HExists { key: k, .. }
        | Cmd::HMGet { key: k, .. }
        | Cmd::HIncrBy { key: k, .. }
        | Cmd::SAdd { key: k, .. }
        | Cmd::SRem { key: k, .. }
        | Cmd::SIsMember { key: k, .. }
        | Cmd::SPop { key: k, .. }
        | Cmd::ZAdd { key: k, .. }
        | Cmd::ZRange { key: k, .. }
        | Cmd::ZScore { key: k, .. }
        | Cmd::ZRem { key: k, .. }
        | Cmd::ZIncrBy { key: k, .. }
        | Cmd::ZRank { key: k, .. }
        | Cmd::ZCount { key: k, .. }
        | Cmd::ZPop { key: k, .. }
        | Cmd::ZRemRange { key: k, .. }
        | Cmd::ZMScore { key: k, .. }
        | Cmd::ZRandMember { key: k, .. }
        | Cmd::LPush { key: k, .. }
        | Cmd::LPop { key: k, .. }
        | Cmd::LLen(k)
        | Cmd::LRange { key: k, .. }
        | Cmd::LIndex { key: k, .. }
        | Cmd::LSet { key: k, .. }
        | Cmd::LInsert { key: k, .. }
        | Cmd::LRem { key: k, .. }
        | Cmd::LTrim { key: k, .. }
        | Cmd::LPos { key: k, .. } => push(k),
        Cmd::Del(keys) | Cmd::Exists(keys) => keys.iter().for_each(|k| push(k)),
        Cmd::MGet(keys) => keys.iter().for_each(|k| push(k)),
        Cmd::MSet(pairs) => pairs.iter().for_each(|(k, _)| push(k)),
        _ => return false,
    }
    true
}

/// Champ (Hash), membre (Set, ZSet) d'une commande de [`hint_keys`] : la descente
/// AMAC de sa clé enchaîne sur sa descente dans le conteneur (préchargement
/// seul). Le premier quand il y en a plusieurs. ZSet : ce qui suit l'index
/// ([`oxidart::ZProbe`]).
pub fn hint_field<'c>(cmd: &'c Cmd<'_>) -> Option<(&'c [u8], oxidart::ZProbe)> {
    use oxidart::ZProbe::{Add, Index, Tree};
    match cmd {
        Cmd::HGet { field, .. } | Cmd::HExists { field, .. } => Some((field, Index)),
        Cmd::HIncrBy { field, .. } | Cmd::SIsMember { member: field, .. } => Some((field, Index)),
        Cmd::HSet { fields, .. } => fields.first().map(|(f, _)| (*f, Index)),
        Cmd::HDel { fields, .. } | Cmd::HMGet { fields, .. } => fields.first().map(|f| (*f, Index)),
        Cmd::SAdd { members, .. } => members.first().map(|m| (m.as_slice(), Index)),
        Cmd::SRem { members, .. } => members.first().map(|m| (*m, Index)),
        Cmd::ZScore { member, .. } => Some((member, Index)),
        Cmd::ZMScore { members, .. } => members.first().map(|m| (*m, Index)),
        Cmd::ZRank { member, .. } => Some((member, Tree)),
        Cmd::ZIncrBy { member, .. } => Some((member, Tree)),
        Cmd::ZRem { members, .. } => members.first().map(|m| (*m, Tree)),
        // INCR : nouveau score inconnu avant l'exécution, l'ancienne entrée seule ; NX / XX :
        // la chaîne s'arrête dès que rien ne sera écrit
        Cmd::ZAdd { members, flags, .. } => members.first().map(|&(s, m)| {
            let p = match () {
                _ if flags.incr => oxidart::ZProbe::Tree,
                _ if flags.nx => oxidart::ZProbe::AddNx(s),
                _ if flags.xx => oxidart::ZProbe::AddXx(s),
                _ => Add(s),
            };
            (m, p)
        }),
        Cmd::ZRange { range: radixox_lib::cmd::ZRangeBy::Rank(start, stop), rev, limit: None, .. } => {
            Some((&[][..], oxidart::ZProbe::Rank { start: *start, stop: *stop, rev: *rev }))
        }
        // par score : la borne de départ (REV : la haute), LIMIT compris
        Cmd::ZRange { range: radixox_lib::cmd::ZRangeBy::Score(min, max), rev, limit, .. } => {
            let (offset, count) = match *limit {
                Some((o, _)) if o < 0 => return None,
                Some((o, c)) => (o.min(u32::MAX as i64) as u32, if c < 0 { oxidart::RANK_AHEAD as i64 } else { c }),
                None => (0, oxidart::RANK_AHEAD as i64),
            };
            let cnt = count.clamp(0, oxidart::RANK_AHEAD as i64) as u8;
            let (b, after_equal) = if *rev { (max, !max.excl) } else { (min, min.excl) };
            Some((&[][..], oxidart::ZProbe::Score { s: oxidart::zset::encode_score(b.value), after_equal, rev: *rev, offset, cnt }))
        }
        _ => None,
    }
}

/// Comme [`execute_into`], avec `keys` = [`hint_keys`]`(cmd)` et l'indice de
/// la descente AMAC de chacune, dans une fenêtre ouverte
/// (`OxidArt::begin_window`).
#[inline(always)]
pub fn execute_hinted(cmd: Cmd<'_>, art: &mut OxidArt, keys: &[&[u8]], hints: &[oxidart::Hint], out: &mut Vec<u8>) {
    let h = hints[0];
    let frame = match cmd {
        Cmd::Get(key) => cmd_get_hinted(art, key, h),
        Cmd::Set { key, val, opts } => cmd_set_hinted(art, key, val, opts, h),
        Cmd::SetNx { key, val } => cmd_setnx_hinted(art, key, val, h),
        Cmd::Type(key) => cmd_type_hinted(art, key, h),
        Cmd::Ttl(key) => cmd_ttl_hinted(art, key, false, h),
        Cmd::Pttl(key) => cmd_ttl_hinted(art, key, true, h),
        Cmd::Expire { key, dur } => Frame::Integer(art.expire_hinted(key, dur, h) as i64),
        Cmd::Persist(key) => Frame::Integer(art.persist_hinted(key, h) as i64),
        Cmd::Incr(key) => cmd_incrby_hinted(art, key, 1, h),
        Cmd::Decr(key) => cmd_incrby_hinted(art, key, -1, h),
        Cmd::IncrBy { key, delta } => cmd_incrby_hinted(art, key, delta, h),
        Cmd::DecrBy { key, delta } => cmd_incrby_hinted(art, key, delta.wrapping_neg(), h),
        Cmd::Del(keys) => {
            let mut n = 0;
            for (j, (k, &h)) in keys.iter().zip(hints).enumerate() {
                prefetch_next(art, hints, j);
                n += art.del_hinted(k, h) as i64;
            }
            Frame::Integer(n)
        }
        Cmd::Exists(keys) => {
            let mut n = 0;
            for (j, (k, &h)) in keys.iter().zip(hints).enumerate() {
                prefetch_next(art, hints, j);
                n += art.exists_hinted(k, h) as i64;
            }
            Frame::Integer(n)
        }
        Cmd::MSet(pairs) => {
            for (j, ((k, v), &h)) in pairs.iter().zip(hints).enumerate() {
                prefetch_next(art, hints, j);
                art.set_cond_hinted(k, None, oxidart::value::Value::String(v.clone()), None, h);
            }
            resp_ok()
        }
        Cmd::MGet(keys) => {
            use oxidart::krange::RangeVal;
            let mut reply = slices::Reply::new(out, slices::buf_for(keys.len(), slices::ITEM_MAX));
            reply.array(keys.len());
            for (j, (k, &h)) in keys.iter().zip(hints).enumerate() {
                prefetch_next(art, hints, j);
                match art.str_hinted(k, h) {
                    Some(RangeVal::Bytes(b)) => reply.value(b),
                    Some(RangeVal::Int(n)) => reply.int(n),
                    None => reply.raw(b"$-1\r\n"),
                }
            }
            reply.finish();
            return;
        }
        Cmd::ZRange { key, range, rev, limit, with_scores } => {
            art.with_hint(key, h, |art| zset::zrange_reply(art, key, range, rev, limit, with_scores, out));
            return;
        }
        Cmd::HGet { key, field } => {
            art.with_hint(key, h, |art| hash::hget_reply(art, key, field, out));
            return;
        }
        Cmd::HMGet { key, fields } => {
            art.with_hint(key, h, |art| hash::hmget_reply(art, key, &fields, out));
            return;
        }
        Cmd::LRange { key, start, stop } => {
            art.with_hint(key, h, |art| list::lrange_reply(art, key, start, stop, out));
            return;
        }
        Cmd::SMembers(key) => {
            art.with_hint(key, h, |art| sset::smembers_reply(art, key, out));
            return;
        }
        Cmd::HGetAll(key) => {
            art.with_hint(key, h, |art| hash::hgetall_reply(art, key, true, true, out));
            return;
        }
        Cmd::HKeys(key) => {
            art.with_hint(key, h, |art| hash::hgetall_reply(art, key, true, false, out));
            return;
        }
        Cmd::HVals(key) => {
            art.with_hint(key, h, |art| hash::hgetall_reply(art, key, false, true, out));
            return;
        }
        Cmd::ZScore { key, member } => {
            art.with_hint(key, h, |art| zset::zscore_reply(art, key, member, out));
            return;
        }
        Cmd::ZMScore { key, members } => {
            art.with_hint(key, h, |art| zset::zmscore_reply(art, key, &members, out));
            return;
        }
        Cmd::ZIncrBy { key, delta, member } => {
            art.with_hint(key, h, |art| zset::zincrby_reply(art, key, delta, member, out));
            return;
        }
        Cmd::ZRandMember { key, count, with_scores } => {
            art.with_hint(key, h, |art| zset::zrandmember_reply(art, key, count, with_scores, out));
            return;
        }
        cmd => execute_with_hint(cmd, art, keys[0], h),
    };
    encode_reply(out, frame);
}

/// Hash, Set, ZSet : la commande normale, sa clé partant de l'indice (hors du
/// chemin des commandes string, qui n'a pas à porter le cadre d'`execute_sync`).
#[inline(never)]
fn execute_with_hint(cmd: Cmd<'_>, art: &mut OxidArt, key: &[u8], hint: oxidart::Hint) -> Frame {
    art.with_hint(key, hint, |art| execute_sync(cmd, art))
}

/// Dans une commande à plusieurs clés : précharge la valeur de la clé j+2.
#[inline]
fn prefetch_next(art: &OxidArt, hints: &[oxidart::Hint], j: usize) {
    if let Some(&h) = hints.get(j + 2) {
        art.prefetch_hint_value(h);
    }
}

// ── Command execution ─────────────────────────────────────────────────────────

pub fn execute_sync(cmd: Cmd<'_>, art: &mut OxidArt) -> Frame {
    match cmd {
        // ── String / Keys ────────────────────────────────────────────────────
        Cmd::Get(key) => cmd_get(art, key),
        Cmd::Set { key, val, opts } => cmd_set(art, key, val, opts),
        Cmd::SetNx { key, val } => cmd_setnx(art, key, val),
        Cmd::MSet(pairs) => cmd_mset(art, &pairs),
        Cmd::Del(keys) => cmd_del(art, &keys),
        Cmd::Exists(keys) => cmd_exists(art, &keys),
        Cmd::Type(key) => cmd_type(art, key),
        // ── TTL ──────────────────────────────────────────────────────────────
        Cmd::Ttl(key) => cmd_ttl(art, key),
        Cmd::Pttl(key) => cmd_pttl(art, key),
        Cmd::Expire { key, dur } => cmd_expire(art, key, dur),
        Cmd::Persist(key) => cmd_persist(art, key),
        // ── Counters ─────────────────────────────────────────────────────────
        Cmd::Incr(key) => cmd_incr(art, key),
        Cmd::Decr(key) => cmd_decr(art, key),
        Cmd::IncrBy { key, delta } => cmd_incrby(art, key, delta),
        Cmd::DecrBy { key, delta } => cmd_decrby(art, key, delta),
        // ── Server ───────────────────────────────────────────────────────────
        Cmd::DbSize => cmd_dbsize(art),
        Cmd::Time => string::cmd_time(),
        Cmd::RandomKey => string::cmd_randomkey(art),
        // ── Strings et clés, lot 1 ───────────────────────────────────────────
        Cmd::Append { key, val } => string::cmd_append(art, key, val),
        Cmd::StrLen(key) => string::cmd_strlen(art, key),
        Cmd::GetRange { key, start, end } => string::cmd_getrange(art, key, start, end),
        Cmd::SetRange { key, off, val } => string::cmd_setrange(art, key, off, val),
        Cmd::GetSet { key, val } => string::cmd_getset(art, key, val),
        Cmd::GetDel(key) => string::cmd_getdel(art, key),
        Cmd::GetEx { key, op } => string::cmd_getex(art, key, op),
        Cmd::IncrByFloat { key, incr } => string::cmd_incrbyfloat(art, key, incr),
        Cmd::MSetNx(pairs) => string::cmd_msetnx(art, &pairs),
        Cmd::ExpireOpt { key, at, cond, name } => string::cmd_expire_opt(art, key, at, cond, name),
        Cmd::ExpireTime { key, ms } => string::cmd_expiretime(art, key, ms),
        Cmd::Touch(keys) => string::cmd_touch(art, &keys),
        Cmd::Rename { src, dst, nx } => string::cmd_rename(art, src, dst, nx),
        // ── Hash ─────────────────────────────────────────────────────────────
        Cmd::HSet { key, fields } => cmd_hset(art, key, &fields),
        Cmd::HGet { key, field } => cmd_hget(art, key, field),
        Cmd::HGetAll(key) => cmd_hgetall(art, key),
        Cmd::HDel { key, fields } => cmd_hdel(art, key, &fields),
        Cmd::HExists { key, field } => cmd_hexists(art, key, field),
        Cmd::HLen(key) => cmd_hlen(art, key),
        Cmd::HKeys(key) => cmd_hkeys(art, key),
        Cmd::HVals(key) => cmd_hvals(art, key),
        Cmd::HMGet { key, fields } => cmd_hmget(art, key, &fields),
        Cmd::HIncrBy { key, field, delta } => cmd_hincrby(art, key, field, delta),
        Cmd::HSetNx { key, field, val } => hash::cmd_hsetnx(art, key, field, val),
        Cmd::HStrLen { key, field } => hash::cmd_hstrlen(art, key, field),
        Cmd::HIncrByFloat { key, field, incr } => hash::cmd_hincrbyfloat(art, key, field, incr),
        // ── Set ──────────────────────────────────────────────────────────────
        Cmd::SAdd { key, members } => cmd_sadd(art, key, &members),
        Cmd::SRem { key, members } => cmd_srem(art, key, &members),
        Cmd::SIsMember { key, member } => cmd_sismember(art, key, member),
        Cmd::SCard(key) => cmd_scard(art, key),
        Cmd::SMembers(key) => cmd_smembers(art, key),
        Cmd::SPop { key, count } => cmd_spop(art, key, count),
        Cmd::SMove { src, dst, member } => sset::cmd_smove(art, src, dst, member),
        // ── ZSet ─────────────────────────────────────────────────────────────
        Cmd::ZAdd { key, flags, members } => cmd_zadd(art, key, flags, &members),
        Cmd::ZCard(key) => cmd_zcard(art, key),
        Cmd::ZRange { key, range, rev, limit, with_scores } => cmd_zrange(art, key, range, rev, limit, with_scores),
        Cmd::ZRank { key, member, rev, with_score } => cmd_zrank(art, key, member, rev, with_score),
        Cmd::ZCount { key, range } => cmd_zcount(art, key, range),
        Cmd::ZPop { key, max, count } => cmd_zpop(art, key, max, count),
        Cmd::ZRemRange { key, range } => cmd_zremrange(art, key, range),
        Cmd::ZScore { key, member } => cmd_zscore(art, key, member),
        Cmd::ZRem { key, members } => cmd_zrem(art, key, &members),
        Cmd::ZIncrBy { key, delta, member } => cmd_zincrby(art, key, delta, member),
        Cmd::ZSetOp { op, dest, keys, weights, agg, with_scores } => zset::cmd_zsetop(art, op, dest, &keys, &weights, agg, with_scores),
        Cmd::ZInterCard { keys, limit } => zset::cmd_zintercard(art, &keys, limit),
        // ── List ─────────────────────────────────────────────────────────────
        Cmd::LPush { key, vals, right, exists } => list::cmd_lpush(art, key, &vals, right, exists),
        Cmd::LPop { key, right, count } => list::cmd_lpop(art, key, right, count),
        // ── Bitset ───────────────────────────────────────────────────────────
        Cmd::SetBit { key, off, on } => bitset::cmd_setbit(art, key, off, on),
        Cmd::GetBit { key, off } => bitset::cmd_getbit(art, key, off),
        Cmd::BitCount { key, range } => bitset::cmd_bitcount(art, key, range),
        Cmd::BitOp { op, dest, keys } => bitset::cmd_bitop(art, op, dest, &keys),
        Cmd::BitPos { key, bit, start, end, bits } => bitset::cmd_bitpos(art, key, bit, start, end, bits),
        Cmd::LLen(key) => list::cmd_llen(art, key),
        Cmd::LRange { key, start, stop } => list::cmd_lrange(art, key, start, stop),
        Cmd::LIndex { key, index } => list::cmd_lindex(art, key, index),
        Cmd::LSet { key, index, val } => list::cmd_lset(art, key, index, val),
        Cmd::LInsert { key, after, pivot, val } => list::cmd_linsert(art, key, after, pivot, val),
        Cmd::LRem { key, count, val } => list::cmd_lrem(art, key, count, val),
        Cmd::LTrim { key, start, stop } => list::cmd_ltrim(art, key, start, stop),
        Cmd::LPos { key, val, rank, count, maxlen } => list::cmd_lpos(art, key, val, rank, count, maxlen),
        Cmd::LMove { src, dst, from_right, to_right } => list::cmd_lmove(art, src, dst, from_right, to_right),
        // les bloquantes passent par le cœur (attente, service direct) ; ici, sans attente
        Cmd::BPop { keys, right, .. } => list::try_bpop(art, &keys, right).unwrap_or(Frame::NullArray),
        Cmd::BLMove { src, dst, from_right, to_right, .. } => {
            list::try_blmove(art, src, dst, from_right, to_right).unwrap_or(Frame::NullArray)
        }
        Cmd::BZPop { keys, max, .. } => zset::try_bzpop(art, &keys, max).unwrap_or(Frame::NullArray),
        // ── Should not reach here (handled in dispatch) ───────────────────
        Cmd::FlushDb
        | Cmd::SRandMember { .. }
        | Cmd::HRandField { .. }
        | Cmd::ZRandMember { .. }
        | Cmd::SMIsMember { .. }
        | Cmd::ZMScore { .. }
        | Cmd::Ping(_)
        | Cmd::Quit
        | Cmd::Echo(_)
        | Cmd::Select(_)
        | Cmd::Subscribe(_)
        | Cmd::Unsubscribe(_)
        | Cmd::Publish { .. }
        | Cmd::PSubscribe(_)
        | Cmd::PUnsubscribe(_)
        | Cmd::Pubsub(_)
        | Cmd::Keys(_)
        | Cmd::KRange { .. }
        | Cmd::Scan { .. }
        | Cmd::ZScan { .. }
        | Cmd::SScan { .. }
        | Cmd::HScan { .. }
        | Cmd::MGet(_)
        | Cmd::Unlink(_)
        | Cmd::BgSave
        | Cmd::BgSaveReserve(_)
        | Cmd::Config(_)
        | Cmd::BgRewriteAof
        | Cmd::Save
        | Cmd::LastSave
        | Cmd::DebugDigest(_)
        | Cmd::Replicate(_)
        | Cmd::ReplicaOf(_)
        | Cmd::RxHello(_)
        | Cmd::RxLoad(_)
        | Cmd::RxBlock(_)
        | Cmd::RxTick(_)
        | Cmd::Wait { .. }
        | Cmd::Info
        | Cmd::Shutdown { .. }
        | Cmd::Auth { .. }
        | Cmd::Hello(_)
        | Cmd::Client(_)
        | Cmd::Command(_)
        | Cmd::HMSet { .. }
        | Cmd::Empty
        | Cmd::Invalid { .. } => unreachable!(),
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Sections `# Server` et `# Stats` d'`INFO` (la persistance vient du cœur).
pub fn info_server(out: &mut String, io_threads: u8, io_engine: &str) {
    use core::fmt::Write as _;
    let _ = write!(
        out,
        "# Server\r\nredis_version:7.0.0\r\nradixox_version:{}\r\nio_threads:{io_threads}\r\nio_engine:{io_engine}\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
}

pub fn info_stats(out: &mut String) {
    use core::fmt::Write as _;
    let _ = write!(out, "# Stats\r\nscan_cursors:{}\r\n", scan::active_cursors());
}

/// Section `# Memory` d'`INFO` (MEMORY_ARCH.md §16.8) : objets externes, grands objets (§18), pool.
pub fn info_memory(out: &mut String, gc_enabled: bool, gc_running: bool, gc_max_slice_us: u64) {
    use radixox_lib::raw_alloc::external;
    use core::fmt::Write as _;
    let _ = write!(
        out,
        "# Memory\r\nmem_external_bytes:{}\r\nmem_external_objects:{}\r\nmem_bigbuf_bytes:{}\r\n",
        external::bytes(),
        external::objects(),
        radixox_lib::big_buf::bytes(),
    );
    // Objets à poignée (membres des grands ZSet, MEMORY_ARCH.md §19.5).
    let (handles, table) = radixox_lib::handle::stats();
    let _ = write!(out, "mem_handles_live:{handles}\r\nmem_handles_table_bytes:{table}\r\n");
    // Grands objets et épinglés (MEMORY_ARCH.md §18.7) : absent tant que rien n'y est alloué.
    if let Some(l) = radixox_lib::large::stats() {
        let _ = write!(
            out,
            "mem_large_held_bytes:{}\r\nmem_large_dirty_bytes:{}\r\nmem_large_released_bytes:{}\r\n\
             mem_large_top_bytes:{}\r\nmem_slab_held_bytes:{}\r\nmem_slab_live_bytes:{}\r\n",
            l.held_bytes, l.dirty_bytes, l.released_bytes, l.top_bytes, l.slab_held_bytes, l.slab_live_bytes,
        );
    }
    if cfg!(not(radixox_sysalloc)) {
        use radixox_lib::raw_alloc::heap;
        let _ = write!(out, "mem_heap_bytes:{}\r\nmem_heap_peak_bytes:{}\r\n", heap::bytes(), heap::peak());
    }
    // Pool (MEMORY_ARCH.md §16.8) : absent tant qu'il n'a rien alloué, ou sous `--cfg radixox_nopool`.
    if let Some((st, reserve)) = radixox_lib::pool::stats() {
        let held = st.held_blocks * radixox_lib::pool::BLOCK as u64;
        let frag = if held == 0 { 0.0 } else { 1.0 - st.live_bytes as f64 / held as f64 };
        let _ = write!(
            out,
            "mem_pool_live_bytes:{}\r\nmem_pool_held_bytes:{held}\r\nmem_pool_fragmentation:{frag:.2}\r\n\
             mem_pool_pages_active:{}\r\nmem_pool_pages_empty:{}\r\nmem_pool_pages_released:{}\r\n\
             mem_pool_sync_faults:{}\r\nmem_pool_range_full:{}\r\nmem_pool_reserve_bytes:{reserve}\r\n",
            st.live_bytes,
            st.pages_active,
            st.pages_empty,
            st.pages_released,
            st.sync_faults,
            st.range_full,
        );
        let r = radixox_lib::pool::recycle_stats().unwrap_or_default();
        let _ = write!(
            out,
            "recycle_hits:{}\r\nrecycle_misses:{}\r\nrecycle_pushed:{}\r\nrecycle_full:{}\r\nrecycle_stale:{}\r\n\
             recycle_lost_bytes:{}\r\nrecycle_entries:{}\r\nrecycle_bytes:{}\r\n",
            r.hits, r.misses, r.pushed, r.full, r.stale, r.lost_bytes, r.entries, r.bytes,
        );
        let g = radixox_lib::pool::gc_stats().unwrap_or_default();
        let _ = write!(
            out,
            "gc_enabled:{}\r\ngc_running:{}\r\ngc_passes:{}\r\ngc_evacuated_objects:{}\r\n\
             gc_evacuated_bytes:{}\r\ngc_pinned:{}\r\ngc_copied_shared:{}\r\ngc_unmarked_blocks:{}\r\ngc_fresh_pages:{}\r\n\
             gc_last_pass_ms:{}\r\ngc_marked_blocks:{}\r\ngc_reserve_bytes:{reserve}\r\n\
             gc_max_slice_us:{gc_max_slice_us}\r\n",
            gc_enabled as u8,
            gc_running as u8,
            g.passes,
            g.evacuated_objects,
            g.evacuated_bytes,
            g.pinned,
            g.copied_shared,
            g.unmarked_blocks,
            g.fresh_pages,
            g.last_pass_ms,
            g.marked_blocks,
        );
    }
    // Compteurs au-delà de 127 détenteurs (MEMORY_ARCH.md §10.2 ter).
    let (slots, copies) = radixox_lib::shared_byte::rc_overflow_stats();
    let _ = write!(out, "mem_rc_overflow_slots:{slots}\r\nmem_rc_overflow_copies:{copies}\r\n");
}

/// Total résident compté, contre le RSS du processus (MEMORY_ARCH.md §10.1) : pages
/// résidentes (`mincore`) de chaque région à nous — pool, `large` (tas Rust et slabs de
/// classes compris), chaque HiSlab, table des poignées, tables par bloc et par granule —,
/// plus `BigBuf` et le repli libc compté. `mem_untracked_bytes` = `RssAnon` − ce total :
/// pile, binaire, ce que la libc tient pour elle (~1–2 Mo, fixes) ; s'il grandit avec les
/// données, une région manque.
pub fn info_memory_total(out: &mut String, slabs: &[(&str, (u64, u64, u64))]) {
    use core::fmt::Write as _;
    let mut slabs_total = 0u64;
    for &(name, (touched, live, resident)) in slabs {
        let _ = write!(
            out,
            "mem_hislab_{name}_bytes:{resident}\r\nmem_hislab_{name}_touched_bytes:{touched}\r\nmem_hislab_{name}_live_bytes:{live}\r\n"
        );
        slabs_total += resident;
    }
    let pool = radixox_lib::pool::resident();
    let large = radixox_lib::large::resident();
    let handles = radixox_lib::handle::table_resident();
    let direct = radixox_lib::raw_alloc::heap::direct_bytes();
    let _ = write!(
        out,
        "mem_hislab_bytes:{slabs_total}\r\nmem_pool_resident_bytes:{pool}\r\nmem_large_resident_bytes:{large}\r\nmem_handles_table_resident_bytes:{handles}\r\nmem_direct_bytes:{direct}\r\n"
    );
    let tracked = slabs_total + pool + large + handles + direct + radixox_lib::big_buf::bytes();
    let (rss, anon) = proc_rss();
    let _ = write!(
        out,
        "mem_tracked_bytes:{tracked}\r\nmem_rss_bytes:{rss}\r\nmem_rss_anon_bytes:{anon}\r\nmem_untracked_bytes:{}\r\n\
         mem_charged_bytes:{}\r\nmem_charged_peak_bytes:{}\r\n",
        anon as i64 - tracked as i64,
        radixox_lib::pages::charged(),
        radixox_lib::pages::peak()
    );
}

/// `(VmRSS, RssAnon)` du processus en octets (`/proc/self/status`, lu à la demande).
fn proc_rss() -> (u64, u64) {
    let Ok(s) = crate::fs::read("/proc/self/status") else { return (0, 0) };
    let s = String::from_utf8_lossy(&s);
    let kb = |key: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map_or(0, |k| k * 1024)
    };
    (kb("VmRSS:"), kb("RssAnon:"))
}

pub fn encode_krange(out: &mut Vec<u8>, range: &oxidart::krange::RangeOut<'_>) {
    use oxidart::krange::RangeVal;
    let mut reply = slices::Reply::new(out, slices::buf_max());
    reply.array(2 * range.len());
    for (key, val) in range.iter() {
        reply.bulk(key);
        match val {
            RangeVal::Bytes(b) => reply.value(b),
            RangeVal::Int(n) => reply.int(n),
        }
        if reply.over() {
            break;
        }
    }
    reply.finish();
}

/// Réponse SCAN : [curseur, [clés…]], le curseur en bulk string décimale.
pub fn encode_scan(out: &mut Vec<u8>, cursor: u64, page: &oxidart::krange::ScanPage) {
    let mut reply = scan::page_reply(out, cursor, page.len());
    page.iter().for_each(|key| reply.bulk(key));
    reply.finish();
}

fn mget_reply(out: &mut Vec<u8>, vals: &[Option<oxidart::krange::RangeVal<'_>>]) {
    use oxidart::krange::RangeVal;
    let mut reply = slices::Reply::new(out, slices::buf_for(vals.len(), slices::ITEM_MAX));
    reply.array(vals.len());
    for v in vals {
        match *v {
            Some(RangeVal::Bytes(b)) => reply.value(b),
            Some(RangeVal::Int(n)) => reply.int(n),
            None => reply.raw(b"$-1\r\n"),
        }
        if reply.over() {
            break;
        }
    }
    reply.finish();
}

/// Place à prendre dans le budget de sortie avant d'exécuter `cmd` sous `maxmemory`, en plus
/// de la réserve ordinaire de la connexion (0 : elle suffit). Majorant, d'après la commande
/// seule : ce qui ne sert pas est rendu aussitôt.
#[inline]
pub fn reply_need(cmd: &Cmd<'_>) -> usize {
    use slices::{ITEM_MAX, buf_for, buf_max, reserve_for, work_max};
    // taille des éléments inconnue (membres et clés recopiés)
    let whole = |n: u64| if n > 1 { reserve_for(buf_max(), work_max()) } else { 0 };
    match cmd {
        Cmd::MGet(keys) => reserve_for(buf_for(keys.len(), ITEM_MAX), 0),
        Cmd::HMGet { fields, .. } => reserve_for(buf_for(fields.len(), ITEM_MAX), 0),
        Cmd::SMIsMember { members, .. } => reserve_for(buf_for(members.len(), sset::FLAG), 0),
        Cmd::ZMScore { members, .. } => reserve_for(buf_for(members.len(), zset::SCORE_MAX), 0),
        Cmd::SRandMember { count: Some(n), .. }
        | Cmd::HRandField { count: Some(n), .. }
        | Cmd::ZRandMember { count: Some(n), .. } => whole(n.unsigned_abs()),
        Cmd::LPop { count: Some(n), .. } | Cmd::SPop { count: Some(n), .. } | Cmd::ZPop { count: Some(n), .. } => whole(*n),
        Cmd::LPos { count: Some(n), .. } => whole(if *n == 0 { u64::MAX } else { *n }),
        Cmd::KRange { count, .. } => whole(*count as u64),
        Cmd::ZSetOp { dest: None, .. } => whole(u64::MAX),
        Cmd::Keys(_) => room(),
        // page de `page_max` octets, en éléments puis encodée
        Cmd::Scan { .. } | Cmd::SScan { .. } | Cmd::HScan { .. } | Cmd::ZScan { .. } => work_max(),
        _ => 0,
    }
}

/// Place d'une collection relue en entier ([`slices::with_room`]).
pub fn room() -> usize {
    slices::reserve_for(slices::buf_max(), 0)
}

/// Lecture d'une collection entière ([`slices::Reply::whole`]), à refaire si elle demande de
/// la place.
pub fn reread<'a>(cmd: &Cmd<'a>) -> Option<Cmd<'a>> {
    Some(match *cmd {
        Cmd::HGetAll(k) => Cmd::HGetAll(k),
        Cmd::HKeys(k) => Cmd::HKeys(k),
        Cmd::HVals(k) => Cmd::HVals(k),
        Cmd::SMembers(k) => Cmd::SMembers(k),
        Cmd::LRange { key, start, stop } => Cmd::LRange { key, start, stop },
        Cmd::ZRange { key, range, rev, limit, with_scores } => Cmd::ZRange { key, range, rev, limit, with_scores },
        _ => return None,
    })
}

/// Entier en bulk string (GET/MGET d'une valeur Int), sans allocation.
pub fn encode_int_bulk(buf: &mut Vec<u8>, n: i64) {
    // chiffres écrits en place (`write_usize`), sans tampon relu par `memcpy`
    use radixox_lib::shared_frame::write_usize;
    let m = n.unsigned_abs() as usize;
    let len = m.checked_ilog10().map_or(1, |l| l as usize + 1) + (n < 0) as usize;
    buf.push(b'$');
    write_usize(buf, len);
    buf.extend_from_slice(b"\r\n");
    if n < 0 {
        buf.push(b'-');
    }
    write_usize(buf, m);
    buf.extend_from_slice(b"\r\n");
}

pub fn resp_pong(msg: Option<&[u8]>) -> Frame {
    match msg {
        Some(m) => Frame::BulkString(SharedByte::from_slice(m)),
        None => Frame::SimpleString("PONG"),
    }
}

pub fn resp_ok() -> Frame {
    Frame::SimpleString("OK")
}
