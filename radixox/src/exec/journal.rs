//! Flux de commandes de l'AOF et de la réplication (DURABILITY_DESIGN.md) :
//! les **commandes reçues**, octet pour octet, rangées en blocs d'un tour qui
//! portent le `now` d'oxidart. Les fonctions de commande (`exec/*.rs`) n'en
//! savent rien : le cœur appelle [`plan`] avant d'exécuter une commande et
//! [`finish`] après, avec les octets de sa réponse.
//!
//! - [`plan`] / [`finish`] : ce qu'une commande laisse dans le flux (§3) ;
//! - [`Stream`] : blocs en construction et blocs fermés (§6.1, §7.1) ;
//! - [`Block`] / [`read_block`] : format et validation d'un bloc ;
//! - [`apply`] : rejeu d'une charge sur l'arbre (§9, réplica §10).

#[allow(unused_imports)]
use crate::prelude::*;

use alloc::collections::VecDeque;
use alloc::rc::Rc;

use oxidart::OxidArt;
use radixox_lib::cmd::{Cmd, ExpireArg, GetExOp, MAX_MULTIBULK_LEN, Parse, SetCondition};
use radixox_lib::shared_frame::{encode_array_len, encode_bulk};

use super::client::Client;
use super::jobs::{FlushJob, Step, UnlinkJob};
use super::{Executed, execute_into};

// ── Ce qu'une commande laisse dans le flux (§3) ─────────────────────────────

/// Décidé avant l'exécution (la commande est consommée par l'exécuteur) ;
/// emprunte les octets reçus, pas la commande.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Journal<'a> {
    /// Lecture, commande de connexion ou de serveur.
    Skip,
    /// La frame reçue, sauf réponse d'erreur.
    Verbatim,
    /// La frame reçue, sauf erreur ou réponse qui dit « rien changé » (`:0`,
    /// nul) : `SETNX`, `SET NX|XX`, `DEL`, `UNLINK`, `EXPIRE`, `PERSIST`,
    /// `HDEL`, `SADD`, `SREM`, `ZREM`, `GETDEL`, `GETEX`, `MSETNX`, `RENAMENX`, `SMOVE`… Décidé commande par commande : un `INCR`
    /// qui répond `:0` a écrit.
    IfChanged,
    /// Écriture conditionnelle (condition par drapeau ou par existence) : comme
    /// `IfChanged`, mais journalisée **sans sa condition**, sous la forme de l'effet
    /// inconditionnel. Un réplica (ou un AOF) qui aurait divergé reprend la valeur du
    /// maître au lieu d'échouer en silence sur la condition.
    Uncond(Uncond),
    /// `SPOP` : `SREM <clé> <membres tirés>`, lus dans la réponse (D4).
    SRem { key: &'a [u8] },
    /// Commande bloquante servie à son exécution : l'opération faite (`LPOP` /
    /// `RPOP` / `ZPOPMIN` / `ZPOPMAX` sur la clé de la réponse, `LMOVE`), comme
    /// Redis la propage. Parquée : rien ici, le producteur qui la sert journalise.
    Blocking { op: &'static [u8], lmove: Option<(&'a [u8], &'a [u8], bool, bool)> },
}

pub fn plan<'a>(cmd: &Cmd<'a>) -> Journal<'a> {
    match cmd {
        Cmd::SPop { key, .. } => Journal::SRem { key },
        Cmd::BPop { right, .. } => Journal::Blocking { op: if *right { b"RPOP" } else { b"LPOP" }, lmove: None },
        Cmd::BZPop { max, .. } => Journal::Blocking { op: if *max { b"ZPOPMAX" } else { b"ZPOPMIN" }, lmove: None },
        Cmd::BLMove { src, dst, from_right, to_right, .. } => {
            Journal::Blocking { op: b"LMOVE", lmove: Some((src, dst, *from_right, *to_right)) }
        }
        Cmd::Set { opts, .. } => match opts.condition {
            SetCondition::Always => Journal::Verbatim,
            SetCondition::IfNotExists | SetCondition::IfExists => Journal::Uncond(Uncond::SetCond),
        },
        Cmd::SetNx { .. } => Journal::Uncond(Uncond::Rename(b"SET")),
        Cmd::MSetNx(_) => Journal::Uncond(Uncond::Rename(b"MSET")),
        Cmd::HSetNx { .. } => Journal::Uncond(Uncond::Rename(b"HSET")),
        Cmd::Rename { nx: true, .. } => Journal::Uncond(Uncond::Rename(b"RENAME")),
        Cmd::LPush { exists: true, right, .. } => {
            Journal::Uncond(Uncond::Rename(if *right { b"RPUSH" } else { b"LPUSH" }))
        }
        Cmd::ExpireOpt { at, .. } => Journal::Uncond(Uncond::Expire { at: *at }),
        Cmd::GetEx { op: Some(GetExOp::At(at)), .. } => Journal::Uncond(Uncond::GetEx { at: *at }),
        Cmd::GetEx { op: None, .. } => Journal::Skip,
        Cmd::SMove { .. } => Journal::Uncond(Uncond::SMove),
        Cmd::Del(_)
        | Cmd::Unlink(_)
        | Cmd::Expire { .. }
        | Cmd::Persist(_)
        | Cmd::HDel { .. }
        | Cmd::SAdd { .. }
        | Cmd::SRem { .. }
        | Cmd::ZRem { .. }
        | Cmd::ZRemRange { .. }
        | Cmd::LPop { .. }
        | Cmd::LRem { .. }
        | Cmd::LInsert { .. }
        | Cmd::LMove { .. }
        | Cmd::GetDel(_)
        | Cmd::GetEx { .. } => Journal::IfChanged,
        // INCRBYFLOAT / HINCRBYFLOAT : telles quelles. Redis les propage en `SET … KEEPTTL`
        // / `HSET` parce que son `long double` dépend de la plateforme ; ici le calcul
        // (exec/float.rs) est déterministe, le même binaire rejoue le même résultat.
        // Toutes les écritures (`write_weight` > 0) ; le reste est lu ou
        // propre à la connexion (§3.1).
        c if c.is_write() => Journal::Verbatim,
        _ => Journal::Skip,
    }
}

/// Forme inconditionnelle d'une écriture conditionnelle réussie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncond {
    /// Même arguments sous un autre nom : `SETNX`→`SET`, `MSETNX`→`MSET`,
    /// `HSETNX`→`HSET`, `RENAMENX`→`RENAME`, `LPUSHX`→`LPUSH`, `RPUSHX`→`RPUSH`.
    Rename(&'static [u8]),
    /// `SET k v [EX|PX …] NX|XX` → sans `NX` / `XX`.
    SetCond,
    /// `EXPIRE|PEXPIRE|EXPIREAT|PEXPIREAT k t [NX|XX|GT|LT]` : échéance déjà passée
    /// (la clé a été supprimée) → `DEL k` ; sinon sans l'option.
    Expire { at: ExpireArg },
    /// `GETEX k EX|PX|EXAT|PXAT t` : échéance déjà passée → `DEL k` ; sinon telle quelle.
    GetEx { at: ExpireArg },
    /// `SMOVE src dst m` → `SREM src m` puis `SADD dst m`, dans le même bloc.
    SMove,
}

/// Effet inconditionnel de `raw` (frame exécutée avec succès), encodé dans `cmd`.
/// `false` : frame illisible (ne devrait pas arriver : elle vient d'être exécutée).
fn uncond(u: Uncond, raw: &[u8], now: u64, cmd: &mut Vec<u8>) -> bool {
    let Some(args) = radixox_lib::cmd::frame_args(raw) else { return false };
    let mut put = |parts: &[&[u8]]| {
        encode_array_len(cmd, parts.len());
        for p in parts {
            encode_bulk(cmd, p);
        }
    };
    match u {
        Uncond::Rename(name) => {
            let mut v = args;
            v[0] = name;
            put(&v);
        }
        Uncond::SetCond => {
            // options après `SET k v` : les valeurs d'EX/PX sont numériques, jamais NX/XX
            let v: Vec<&[u8]> = args
                .iter()
                .enumerate()
                .filter(|&(i, a)| i < 3 || !(a.eq_ignore_ascii_case(b"nx") || a.eq_ignore_ascii_case(b"xx")))
                .map(|(_, a)| *a)
                .collect();
            put(&v);
        }
        Uncond::Expire { at } | Uncond::GetEx { at } => {
            if args.len() < 3 {
                return false;
            }
            // même résolution qu'à l'exécution (même horloge) : passée = supprimée
            if at.resolve(now).is_some_and(|(_, past)| past) {
                put(&[b"DEL", args[1]]);
            } else if matches!(u, Uncond::Expire { .. }) {
                put(&args[..3]);
            } else {
                cmd.extend_from_slice(raw);
            }
        }
        Uncond::SMove => {
            let [_, src, dst, m] = args[..] else { return false };
            put(&[b"SREM", src, m]);
            put(&[b"SADD", dst, m]);
        }
    }
    true
}

/// Membres d'un `SREM` au plus : le rejeu lit la commande avec la borne du protocole.
const SREM_MAX_MEMBERS: usize = MAX_MULTIBULK_LEN - 2;
/// Octets de `SREM` ajoutés d'un coup au plus : au-delà, plusieurs blocs, qui restent
/// lisibles ([`MAX_PAYLOAD`]) et passent en `RXBLOCK` (bulk string de 512 Mio au plus).
const SREM_PUSH_MAX: usize = 128 << 20;

/// Après exécution : `reply` = octets de la réponse (vide si la connexion est
/// parquée : `UNLINK` long, dont l'effet est décidé au départ, §5) ; `raw` =
/// la frame reçue.
/// Réponse qui dit « rien n'a changé » (condition non remplie, rien à supprimer…).
fn unchanged(reply: &[u8]) -> bool {
    reply == b":0\r\n" || reply == b"$-1\r\n"
}

/// `tail` : grande valeur de la réponse partie de l'arbre (`exec::BIG_REPLY`), dont
/// `reply` n'a que l'en-tête `$len`.
pub fn finish(j: Journal<'_>, reply: &[u8], tail: Option<&[u8]>, raw: &[u8], now: u64, out: &mut Stream) {
    if reply.first() == Some(&b'-') {
        return;
    }
    match j {
        Journal::Skip => {}
        Journal::Verbatim => out.push(now, raw),
        Journal::IfChanged => {
            if !unchanged(reply) {
                out.push(now, raw);
            }
        }
        Journal::Uncond(u) => {
            if unchanged(reply) {
                return;
            }
            // un seul `push` : SREM + SADD de SMOVE restent dans le même bloc
            let mut cmd = Vec::with_capacity(raw.len() + 32);
            if uncond(u, raw, now, &mut cmd) {
                out.push(now, &cmd);
            } else {
                debug_assert!(false, "frame illisible : {:?}", raw.escape_ascii().to_string());
                out.push(now, raw);
            }
        }
        Journal::Blocking { op, lmove } => {
            let mut cmd = Vec::with_capacity(64);
            match lmove {
                // servie : la réponse est l'élément (nul ou vide : parquée)
                Some((src, dst, fr, tr)) => {
                    if reply.first() != Some(&b'$') || reply.starts_with(b"$-1") {
                        return;
                    }
                    let side = |r: bool| if r { &b"RIGHT"[..] } else { &b"LEFT"[..] };
                    encode_array_len(&mut cmd, 5);
                    for a in [op, src, dst, side(fr), side(tr)] {
                        encode_bulk(&mut cmd, a);
                    }
                }
                // servie : `[clé, …]`
                None => {
                    let mut items: Vec<&[u8]> = Vec::new();
                    if reply.first() != Some(&b'*') || reply.starts_with(b"*-1") || !reply_bulks(reply, &mut items) {
                        return;
                    }
                    let Some(key) = items.first() else { return };
                    encode_array_len(&mut cmd, 2);
                    encode_bulk(&mut cmd, op);
                    encode_bulk(&mut cmd, key);
                }
            }
            out.push(now, &cmd);
        }
        Journal::SRem { key } => {
            let mut members: Vec<&[u8]> = Vec::new();
            if let Some(m) = tail {
                members.push(m);
            } else if !spop_members(reply, &mut members) {
                debug_assert!(false, "réponse de SPOP inattendue : {:?}", reply.escape_ascii().to_string());
                return;
            }
            if members.is_empty() {
                return;
            }
            // En général un seul `SREM`, dans un seul `push` : la commande tient dans un bloc.
            let mut cmd = Vec::with_capacity(32 + key.len() + members.iter().map(|m| m.len() + 16).sum::<usize>().min(SREM_PUSH_MAX));
            let mut rest = &members[..];
            while !rest.is_empty() {
                let mut bytes = 0;
                let n = rest
                    .iter()
                    .take(SREM_MAX_MEMBERS)
                    .take_while(|m| {
                        bytes += m.len();
                        bytes <= SREM_PUSH_MAX
                    })
                    .count()
                    .max(1);
                let (head, later) = rest.split_at(n);
                rest = later;
                encode_array_len(&mut cmd, 2 + n);
                encode_bulk(&mut cmd, b"SREM");
                encode_bulk(&mut cmd, key);
                for m in head {
                    encode_bulk(&mut cmd, m);
                }
                if cmd.len() >= SREM_PUSH_MAX {
                    out.push(now, &cmd);
                    cmd.clear();
                }
            }
            if !cmd.is_empty() {
                out.push(now, &cmd);
            }
        }
    }
}

/// Membres d'une réponse de SPOP : `$n` (un), `*m` de bulk strings, ou nul.
/// `false` : réponse d'une autre forme.
/// Bulk strings d'une réponse (`$n` ou `*m` de bulk strings).
fn reply_bulks<'r>(reply: &'r [u8], into: &mut Vec<&'r [u8]>) -> bool {
    spop_members(reply, into)
}

fn spop_members<'r>(reply: &'r [u8], into: &mut Vec<&'r [u8]>) -> bool {
    fn line(d: &[u8]) -> Option<(i64, usize)> {
        let end = d.windows(2).position(|w| w == b"\r\n")?;
        let n = core::str::from_utf8(&d[1..end]).ok()?.parse().ok()?;
        Some((n, end + 2))
    }
    fn bulk<'r>(d: &'r [u8], into: &mut Vec<&'r [u8]>) -> Option<usize> {
        if d.first() != Some(&b'$') {
            return None;
        }
        let (n, h) = line(d)?;
        if n < 0 {
            return Some(h);
        }
        let end = h.checked_add(n as usize)?;
        into.push(d.get(h..end)?);
        Some(end + 2)
    }
    match reply.first() {
        Some(b'$') => bulk(reply, into) == Some(reply.len()),
        Some(b'*') => {
            let Some((n, mut pos)) = line(reply) else { return false };
            for _ in 0..n.max(0) {
                match bulk(&reply[pos..], into) {
                    Some(k) => pos += k,
                    None => return false,
                }
            }
            pos == reply.len()
        }
        _ => false,
    }
}

// ── Format d'un bloc (§6.1) ─────────────────────────────────────────────────

pub const MAGIC: &[u8; 4] = b"RXJ1";
/// Sémantique des commandes + format. Une version inconnue refuse de démarrer.
pub const VERSION: u16 = 2;
/// Début commun à toutes les versions. Le reste de l'en-tête ([`EXT`]) est compté dans `len` :
/// un binaire qui ne connaît pas la version trouve quand même un CRC exact, donc refuse le bloc
/// au lieu de le prendre pour une écriture coupée (et de tronquer l'AOF).
pub const HEADER: usize = 40;
/// Suite de l'en-tête depuis la version 2 : « durable jusqu'à » (8 octets).
const EXT: usize = 8;
/// Octets avant les commandes, dans les blocs écrits par ce binaire.
pub const PREFIX: usize = HEADER + EXT;
/// `now` d'un bloc : secondes en version 1, millisecondes ensuite.
const MS_PER_SEC: u64 = 1000;
/// Remplissage d'un bloc : fermé dès qu'il atteint 1 MiB. Une commande plus
/// grosse fait un bloc à elle seule (une frame reçue est bornée par
/// `query_limit`, 1 Gio).
pub const FILL: usize = 1 << 20;
/// Plus grosse charge acceptée à la relecture : un bloc presque plein, puis la plus grosse
/// frame, dont `SMOVE` écrit deux fois la clé et le membre (`Uncond::SMove`).
pub const MAX_PAYLOAD: usize = 2 * MAX_FRAME + 2 * FILL;
/// Plus grand champ `len` accepté.
pub const MAX_LEN: usize = MAX_PAYLOAD + EXT;
/// Plus grosse frame reçue (`Config::query_limit`).
pub const MAX_FRAME: usize = 1 << 30;

pub const F_CONT: u16 = 1 << 0;
pub const F_CUT: u16 = 1 << 1;
const F_KNOWN: u16 = F_CONT | F_CUT;
/// Drapeaux qu'un binaire peut ignorer sans se tromper sur l'état (octet haut). Un inconnu de
/// l'octet bas refuse le bloc.
const F_OPTIONAL: u16 = 0xff00;

/// En-tête d'un bloc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub version: u16,
    pub flags: u16,
    /// Octets après [`HEADER`] : suite de l'en-tête, puis commandes.
    pub len: u32,
    pub seq: u64,
    pub offset: u64,
    /// Secondes (l'unité de l'arbre).
    pub now: u64,
    /// Le flux était durable jusqu'à cet offset, sur le disque de **celui qui a écrit** le bloc,
    /// quand il l'a fermé. 0 : rien d'affirmé (version 1, pas d'AOF).
    pub durable: u64,
}

impl Block {
    /// Taille du bloc sur le flux, en-tête compris.
    pub fn size(&self) -> u64 {
        HEADER as u64 + self.len as u64
    }

    /// Champs lus au début de `d` (au moins [`PREFIX`] octets), sans rien vérifier d'autre que
    /// le magic, la version et la longueur : pour chercher un bloc dans une zone abîmée. Le CRC
    /// reste à vérifier avec [`crc_head`].
    pub fn probe(d: &[u8]) -> Option<Self> {
        let b = Self::fields(d);
        (d.starts_with(MAGIC) && b.version == VERSION && (EXT..=MAX_LEN).contains(&(b.len as usize))).then(|| Self {
            durable: le64(d, HEADER),
            ..b
        })
    }

    fn fields(d: &[u8]) -> Self {
        let u16_at = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]);
        let version = u16_at(4);
        let now = le64(d, 32);
        Self {
            version,
            flags: u16_at(6),
            len: u32::from_le_bytes(d[8..12].try_into().unwrap()),
            seq: le64(d, 16),
            offset: le64(d, 24),
            now: if version == 1 { now } else { now / MS_PER_SEC },
            durable: 0,
        }
    }
}

fn le64(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}

/// CRC attendu, et calcul commencé sur l'en-tête : à poursuivre avec les `len` octets suivants.
pub fn crc_head(head: &[u8]) -> (u32, crc32fast::Hasher) {
    let mut h = crc32fast::Hasher::new();
    h.update(&head[0..12]);
    h.update(&head[16..HEADER]);
    (u32::from_le_bytes(head[12..16].try_into().unwrap()), h)
}

fn crc(head: &[u8], body: &[u8]) -> u32 {
    let mut h = crc_head(head).1;
    h.update(body);
    h.finalize()
}

/// Écrit l'en-tête de `b` au début de `blk` (commandes déjà en place), CRC compris.
fn write_header(blk: &mut [u8], b: &Block) {
    let (head, body) = blk.split_at_mut(HEADER);
    body[..EXT].copy_from_slice(&b.durable.to_le_bytes());
    head[0..4].copy_from_slice(MAGIC);
    head[4..6].copy_from_slice(&b.version.to_le_bytes());
    head[6..8].copy_from_slice(&b.flags.to_le_bytes());
    head[8..12].copy_from_slice(&b.len.to_le_bytes());
    head[16..24].copy_from_slice(&b.seq.to_le_bytes());
    head[24..32].copy_from_slice(&b.offset.to_le_bytes());
    head[32..40].copy_from_slice(&(b.now * MS_PER_SEC).to_le_bytes());
    let c = crc(head, body);
    head[12..16].copy_from_slice(&c.to_le_bytes());
}

/// Pourquoi un bloc est refusé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadBlock {
    /// Moins d'octets qu'annoncé (écriture coupée) ou fin du flux.
    Truncated,
    /// En-tête tout à zéro : fin normale d'un segment préalloué.
    Zero,
    Magic,
    Version(u16),
    Flags(u16),
    TooBig,
    Crc,
    /// `len` trop petit pour l'en-tête de sa version.
    Short,
    /// `seq`, `offset` ou `now` ne suit pas le bloc précédent.
    Sequence,
}

impl BadBlock {
    /// Ce qu'une écriture coupée par un crash peut laisser : bloc incomplet,
    /// CRC faux, octets quelconques. Un bloc intact (CRC exact) dont la
    /// version, les drapeaux ou la séquence ne vont pas n'est pas une
    /// coupure : c'est une incohérence, jamais tronquée en silence.
    pub fn is_torn(self) -> bool {
        matches!(self, BadBlock::Truncated | BadBlock::Magic | BadBlock::TooBig | BadBlock::Crc)
    }
}

/// Position attendue du prochain bloc : continuité vérifiée par [`read_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    /// `seq` du dernier bloc lu (0 : aucun).
    pub seq: u64,
    /// Offset de fin du dernier bloc lu.
    pub offset: u64,
    pub now: u64,
}

/// Lit le bloc au début de `d` : en-tête et charge, validés (§6.1). Avance
/// `cur` s'il est valide.
pub fn read_block<'d>(d: &'d [u8], cur: &mut Cursor) -> Result<(Block, &'d [u8]), BadBlock> {
    let head = d.get(..HEADER).ok_or(BadBlock::Truncated)?;
    if head.iter().all(|&b| b == 0) {
        return Err(BadBlock::Zero);
    }
    if &head[0..4] != MAGIC {
        return Err(BadBlock::Magic);
    }
    let mut b = Block::fields(head);
    if b.len as usize > MAX_LEN {
        return Err(BadBlock::TooBig);
    }
    let body = d.get(HEADER..HEADER + b.len as usize).ok_or(BadBlock::Truncated)?;
    // Le CRC d'abord : un en-tête coupé (suivi des zéros de la préallocation)
    // n'est pas « une autre version » ; seul un bloc intact l'est.
    if crc(head, body) != crc_head(head).0 {
        return Err(BadBlock::Crc);
    }
    let payload = match b.version {
        1 => body,
        VERSION => {
            let (ext, payload) = body.split_at_checked(EXT).ok_or(BadBlock::Short)?;
            b.durable = le64(ext, 0);
            payload
        }
        v => return Err(BadBlock::Version(v)),
    };
    if b.flags & !(F_KNOWN | F_OPTIONAL) != 0 {
        return Err(BadBlock::Flags(b.flags));
    }
    if b.seq != cur.seq + 1 || b.offset != cur.offset || b.now < cur.now {
        return Err(BadBlock::Sequence);
    }
    *cur = Cursor { seq: b.seq, offset: b.offset + b.size(), now: b.now };
    Ok((b, payload))
}

// ── Construction des blocs (§7.1) ───────────────────────────────────────────

/// Bloc fermé, encodé (en-tête + charge) : partagé entre l'écrivain de l'AOF
/// et la réplication (backlog, envois), jamais modifié.
pub type Blk = Rc<Vec<u8>>;

/// Le flux du serveur : bloc en cours, blocs fermés en attente de leurs
/// consommateurs (disque, réplicas ; le test les lit).
pub struct Stream {
    /// Bloc en cours : en-tête réservé puis charge.
    cur: Vec<u8>,
    cur_now: u64,
    cur_flags: u16,
    /// Blocs fermés, dans l'ordre, pour l'écrivain de l'AOF (et les tests) ;
    /// rien n'y est gardé si `keep` est faux.
    pub closed: VecDeque<Blk>,
    pub keep: bool,
    /// Chaque bloc fermé y est aussi rangé pour la réplication, si présent :
    /// le cœur le vide à chaque fin de tour (DURABILITY_DESIGN.md §10).
    pub tap: Option<Vec<Blk>>,
    /// Réplica : les blocs viennent de la source ([`push_raw`](Self::push_raw)),
    /// une coupure n'en ferme pas (même numérotation que la source, §10.7).
    pub follow: bool,
    /// Octets de `closed` (tenu par `close` et `take_closed`).
    closed_bytes: u64,
    /// Prochain `seq` (le premier bloc d'une histoire porte 1).
    next_seq: u64,
    /// Octets du flux avant le bloc en cours.
    offset: u64,
    /// Plus grand `now` posé sur l'arbre, écrit ou non (monotonie, §4).
    last_now: u64,
    /// Offset durable sur le disque de ce serveur, tenu par l'écrivain de l'AOF ; écrit dans
    /// chaque bloc fermé ([`Block::durable`]).
    pub durable: u64,
}

impl Default for Stream {
    fn default() -> Self {
        Self::new(Cursor::default())
    }
}

impl Stream {
    /// Reprend après le bloc décrit par `at` (rejeu ou base).
    pub fn new(at: Cursor) -> Self {
        Self {
            cur: vec![0; PREFIX],
            cur_now: 0,
            cur_flags: 0,
            closed: VecDeque::new(),
            keep: true,
            tap: None,
            follow: false,
            closed_bytes: 0,
            next_seq: at.seq + 1,
            offset: at.offset,
            last_now: at.now,
            durable: 0,
        }
    }

    /// Position après le dernier bloc fermé.
    pub fn cursor(&self) -> Cursor {
        Cursor { seq: self.next_seq - 1, offset: self.offset, now: self.last_now }
    }

    /// Horloge du tour, rendue monotone : un `now` plus petit que le plus
    /// grand déjà posé sur l'arbre y est ramené. Pas seulement le dernier
    /// écrit : une lecture à `t` sans écriture peut avoir supprimé une clé
    /// expirée à `t`, qui revivrait si l'horloge reculait ici et pas au rejeu.
    pub fn observe_now(&mut self, now: u64) -> u64 {
        self.last_now = self.last_now.max(now);
        self.last_now
    }

    /// Ajoute une commande au bloc en cours. Un `now` différent (ne devrait
    /// pas arriver dans un tour) ferme le bloc.
    pub fn push(&mut self, now: u64, cmd: &[u8]) {
        let now = self.observe_now(now);
        if self.cur.len() > PREFIX && now != self.cur_now {
            self.close(0);
        }
        self.cur_now = now;
        self.cur.extend_from_slice(cmd);
        if self.cur.len() - PREFIX >= FILL {
            // Suite du même tour : même `now`, drapeau CONT sur le suivant.
            self.close(0);
            self.cur_flags = F_CONT;
            self.cur_now = now;
        }
    }

    /// Marque d'une réponse (DURABILITY_DESIGN.md §7.5) : un offset que le
    /// bloc de la dernière commande journalisée atteindra une fois fermé
    /// (fin des blocs fermés, ou dans le bloc en cours). Un fsync couvre des
    /// blocs entiers : `durable ≥ marque` ⇔ tout ce qui précède est durable.
    pub fn end_mark(&self) -> u64 {
        if self.is_empty() { self.offset } else { self.offset + self.cur.len() as u64 }
    }

    /// Octets des blocs fermés pas encore pris.
    pub fn closed_bytes(&self) -> u64 {
        self.closed_bytes
    }

    /// Prend des blocs fermés, dans l'ordre, en les recopiant à la suite de
    /// `out` tant qu'il reste sous `max` octets (au moins un bloc), sans
    /// dépasser `limit` octets pris en tout (frontière de segment).
    pub fn take_closed(&mut self, out: &mut Vec<u8>, max: usize, limit: u64) {
        let mut taken = 0u64;
        while let Some(b) = self.closed.front()
            && (out.is_empty() || out.len() + b.len() <= max)
            && taken + b.len() as u64 <= limit
        {
            let b = self.closed.pop_front().unwrap();
            self.closed_bytes -= b.len() as u64;
            taken += b.len() as u64;
            out.extend_from_slice(&b);
        }
    }

    /// Point de coupure (DURABILITY_DESIGN.md §8.1) : ferme le bloc en cours
    /// avec `CUT`, même vide, au `now` du tour. Rend la position après lui :
    /// tout ce qui a été exécuté avant y est, rien de ce qui suit.
    pub fn cut(&mut self) -> Cursor {
        if self.follow {
            debug_assert!(self.is_empty(), "réplica : pas de commande locale dans le flux");
            return self.cursor();
        }
        if self.is_empty() {
            self.cur_now = self.last_now;
        }
        self.close(F_CUT);
        self.cursor()
    }

    /// Le bloc en cours n'a pas de commande.
    pub fn is_empty(&self) -> bool {
        self.cur.len() == PREFIX
    }

    /// Fin de tour : ferme le bloc en cours s'il n'est pas vide.
    pub fn end_turn(&mut self) {
        if !self.is_empty() {
            self.close(0);
        }
        self.cur_flags = 0;
    }

    /// Réplica : ajoute un bloc reçu de la source, tel quel (validé par
    /// l'appelant : `b` est son en-tête, il suit le dernier bloc).
    pub fn push_raw(&mut self, blk: Blk, b: &Block) {
        debug_assert!(self.follow && self.is_empty());
        debug_assert_eq!((b.seq, b.offset), (self.next_seq, self.offset), "bloc reçu hors séquence");
        self.next_seq = b.seq + 1;
        self.offset = b.offset + b.size();
        self.last_now = self.last_now.max(b.now);
        if let Some(tap) = &mut self.tap {
            tap.push(blk.clone());
        }
        if self.keep {
            self.closed_bytes += blk.len() as u64;
            self.closed.push_back(blk);
        }
    }

    fn close(&mut self, extra: u16) {
        let len = self.cur.len() - HEADER;
        let b = Block {
            version: VERSION,
            flags: self.cur_flags | extra,
            len: len as u32,
            seq: self.next_seq,
            offset: self.offset,
            now: self.cur_now,
            durable: self.durable,
        };
        let mut blk = core::mem::replace(&mut self.cur, vec![0; PREFIX]);
        write_header(&mut blk, &b);
        let blk = Rc::new(blk);
        if let Some(tap) = &mut self.tap {
            tap.push(blk.clone());
        }
        if self.keep {
            self.closed_bytes += blk.len() as u64;
            self.closed.push_back(blk);
        }
        self.next_seq += 1;
        self.offset += b.size();
        self.cur_flags = 0;
    }
}

// ── Rejeu (§9) ──────────────────────────────────────────────────────────────

/// Charge illisible ou commande qui n'a rien à faire dans un flux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadPayload(pub String);

/// Applique la charge d'un bloc : chaque commande par l'exécuteur normal, avec
/// un client interne authentifié, sans réponse ni journalisation. L'appelant
/// a fait `art.set_now(bloc.now)`. Hors save (reprise au démarrage) : la
/// mémoire des FLUSHDB / UNLINK est rendue tout de suite.
pub fn apply(art: &mut OxidArt, payload: &[u8]) -> Result<(), BadPayload> {
    let mut pending = Vec::new();
    let res = apply_into(art, payload, &mut pending);
    for mut job in pending {
        while job.step(art, usize::MAX) == Step::More {}
    }
    res
}

/// Comme [`apply`], mais la libération qui ne peut pas se faire tout de
/// suite (save en cours : les sous-arbres détachés restent dans la vue T0)
/// est rendue dans `pending`, à faire en fond (réplica). Les clés, elles,
/// disparaissent tout de suite : l'état ne dépend pas de la libération.
pub fn apply_into(art: &mut OxidArt, payload: &[u8], pending: &mut Vec<FlushJob>) -> Result<(), BadPayload> {
    let mut client = Client::new();
    client.authed = true;
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < payload.len() {
        let (cmd, n) = match Cmd::parse(&payload[pos..]) {
            Parse::Done(cmd, n) => (cmd, n),
            Parse::Incomplete => return Err(BadPayload(format!("commande coupée à l'octet {pos}"))),
            Parse::Invalid(e) => return Err(BadPayload(format!("octet {pos} : {e}"))),
        };
        pos += n;
        // Formes écrites par ce binaire ou un plus ancien : un AOF d'avant la
        // réécriture des conditions (`SETNX`, `MSETNX`, `RENAMENX`, `EXPIRE … NX`,
        // `GETEX` sans option…) se relit tel quel.
        let replayable = matches!(plan(&cmd), Journal::Verbatim | Journal::IfChanged | Journal::Uncond(_))
            || matches!(cmd, Cmd::GetEx { .. });
        if matches!(cmd, Cmd::Invalid { .. }) || !replayable {
            return Err(BadPayload(format!(
                "commande hors flux à l'octet {} : {:?}",
                pos - n,
                payload[pos - n..pos].escape_ascii().to_string()
            )));
        }
        out.clear();
        match execute_into(cmd, art, &mut client, &mut out) {
            Executed::Done => {}
            Executed::Runtime(Cmd::Unlink(keys)) => {
                let mut job = FlushJob::from(UnlinkJob::start(art, &keys));
                if job.step(art, usize::MAX) == Step::More {
                    pending.push(job);
                }
            }
            Executed::Runtime(Cmd::FlushDb) => {
                let mut job = FlushJob::start(art);
                if job.step(art, usize::MAX) == Step::More {
                    pending.push(job);
                }
            }
            Executed::Runtime(_) => unreachable!("plan() n'accepte que des écritures"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::prelude::*;
    use super::*;

    fn stream_with(cmds: &[(u64, &[u8])]) -> Stream {
        let mut s = Stream::default();
        for &(now, c) in cmds {
            s.push(now, c);
            s.end_turn();
        }
        s
    }

    fn concat(s: &Stream) -> Vec<u8> {
        s.closed.iter().flat_map(|b| b.iter()).copied().collect()
    }

    #[test]
    fn blocks_roundtrip_and_chain() {
        let s = stream_with(&[(10, b"SET a 1\r\n"), (10, b"SET b 2\r\n"), (12, b"DEL a\r\n")]);
        let d = concat(&s);
        let mut cur = Cursor::default();
        let mut pos = 0;
        let mut payloads = Vec::new();
        while pos < d.len() {
            let (b, p) = read_block(&d[pos..], &mut cur).unwrap();
            pos += b.size() as usize;
            payloads.push((b.seq, b.now, p.to_vec()));
        }
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[2], (3, 12, b"DEL a\r\n".to_vec()));
        assert_eq!(cur, s.cursor());
    }

    #[test]
    fn now_is_monotone() {
        let s = stream_with(&[(10, b"SET a 1\r\n"), (7, b"SET b 2\r\n")]);
        let d = concat(&s);
        let mut cur = Cursor::default();
        let (b1, _) = read_block(&d, &mut cur).unwrap();
        let (b2, _) = read_block(&d[b1.size() as usize..], &mut cur).unwrap();
        assert_eq!((b1.now, b2.now), (10, 10));
    }

    #[test]
    fn big_turn_is_split_with_cont() {
        let mut s = Stream::default();
        let val = vec![b'x'; 300 << 10];
        let mut cmd = Vec::new();
        encode_array_len(&mut cmd, 3);
        encode_bulk(&mut cmd, b"SET");
        encode_bulk(&mut cmd, b"k");
        encode_bulk(&mut cmd, &val);
        for _ in 0..5 {
            s.push(5, &cmd);
        }
        s.end_turn();
        let d = concat(&s);
        let mut cur = Cursor::default();
        let mut pos = 0;
        let mut flags = Vec::new();
        while pos < d.len() {
            let (b, _) = read_block(&d[pos..], &mut cur).unwrap();
            pos += b.size() as usize;
            flags.push(b.flags);
        }
        // 4 commandes remplissent le premier bloc, la 5e part dans la suite.
        assert_eq!(flags, vec![0, F_CONT]);
    }

    #[test]
    fn every_corruption_is_refused() {
        let s = stream_with(&[(10, b"SET a 1\r\n"), (11, b"SET b 2\r\n")]);
        let d = concat(&s);
        let first = PREFIX + 9;
        // Troncature à chaque offset du premier bloc.
        for cut in 0..first {
            let mut cur = Cursor::default();
            assert!(read_block(&d[..cut], &mut cur).is_err(), "coupé à {cut}");
        }
        // Chaque octet altéré (sauf ceux qui ne changent rien : aucun).
        for i in 0..first {
            let mut e = d.clone();
            e[i] ^= 0x40;
            let mut cur = Cursor::default();
            assert!(read_block(&e, &mut cur).is_err(), "octet {i}");
        }
        // Bloc sauté : seq discontinu.
        let mut cur = Cursor::default();
        assert_eq!(read_block(&d[first..], &mut cur), Err(BadBlock::Sequence));
        // En-tête nul : fin normale.
        let mut cur = Cursor::default();
        assert_eq!(read_block(&[0; HEADER], &mut cur), Err(BadBlock::Zero));
    }

    #[test]
    fn unknown_flag_is_refused() {
        let mut s = Stream::default();
        s.push(1, b"SET a 1\r\n");
        s.close(1 << 5);
        let d = concat(&s);
        let mut cur = Cursor::default();
        assert_eq!(read_block(&d, &mut cur), Err(BadBlock::Flags(1 << 5)));
        // Octet haut : ignorable.
        let mut s = Stream::default();
        s.push(1, b"SET a 1\r\n");
        s.close(1 << 12);
        assert_eq!(read_block(&concat(&s), &mut Cursor::default()).unwrap().1, b"SET a 1\r\n");
    }

    /// Bloc de la version 1 (0.7 et avant), octet pour octet.
    fn v1_block(seq: u64, offset: u64, now: u64, payload: &[u8]) -> Vec<u8> {
        let mut d = MAGIC.to_vec();
        d.extend(1u16.to_le_bytes());
        d.extend(0u16.to_le_bytes());
        d.extend((payload.len() as u32).to_le_bytes());
        d.extend([0; 4]);
        for v in [seq, offset, now] {
            d.extend(v.to_le_bytes());
        }
        let c = crc(&d, payload);
        d[12..16].copy_from_slice(&c.to_le_bytes());
        d.extend(payload);
        d
    }

    /// Un segment commencé par une ancienne version et continué par celle-ci se lit d'un trait.
    #[test]
    fn version_1_blocks_are_read_and_continued() {
        let mut d = v1_block(1, 0, 10, b"SET a 1\r\n");
        let mut cur = Cursor::default();
        let (b, p) = read_block(&d, &mut cur).unwrap();
        assert_eq!((b.version, b.now, b.durable, p), (1, 10, 0, &b"SET a 1\r\n"[..]));
        let mut s = Stream::new(cur);
        s.durable = 49;
        s.push(11, b"SET b 2\r\n");
        s.end_turn();
        let first = d.len();
        d.extend(concat(&s));
        let (b, p) = read_block(&d[first..], &mut cur).unwrap();
        assert_eq!((b.version, b.now, b.durable, p), (2, 11, 49, &b"SET b 2\r\n"[..]));
        assert_eq!(cur, s.cursor());
        assert_eq!(Block::probe(&d[first..]), Some(b));
    }

    /// Une version future garde un CRC exact pour nous : refus net, jamais « écriture coupée ».
    #[test]
    fn unknown_version_is_never_taken_for_a_torn_write() {
        let s = stream_with(&[(10, b"SET a 1\r\n")]);
        let mut d = concat(&s);
        d[4..6].copy_from_slice(&3u16.to_le_bytes());
        let c = crc(&d[..HEADER], &d[HEADER..]);
        d[12..16].copy_from_slice(&c.to_le_bytes());
        let e = read_block(&d, &mut Cursor::default()).unwrap_err();
        assert_eq!(e, BadBlock::Version(3));
        assert!(!e.is_torn());
    }

    /// Journal d'une frame exécutée avec la réponse `reply`.
    fn journaled(raw: &[u8], reply: &[u8]) -> Vec<u8> {
        let Parse::Done(cmd, _) = Cmd::parse(raw) else { panic!("frame") };
        let mut s = Stream::default();
        finish(plan(&cmd), reply, None, raw, 1, &mut s);
        s.end_turn();
        let d = concat(&s);
        if d.is_empty() {
            return d;
        }
        let mut cur = Cursor::default();
        let (_, p) = read_block(&d, &mut cur).unwrap();
        p.to_vec()
    }

    fn resp(parts: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        encode_array_len(&mut v, parts.len());
        for p in parts {
            encode_bulk(&mut v, p);
        }
        v
    }

    /// Une écriture conditionnelle réussie est journalisée sans sa condition ; un échec,
    /// pas du tout.
    #[test]
    fn conditions_are_never_journaled() {
        let cases: &[(&[u8], &[u8], &[&[u8]])] = &[
            (b"SET k v NX\r\n", b"+OK\r\n", &[b"SET", b"k", b"v"]),
            (b"set k v ex 10 xx\r\n", b"+OK\r\n", &[b"set", b"k", b"v", b"ex", b"10"]),
            (b"SETNX k v\r\n", b":1\r\n", &[b"SET", b"k", b"v"]),
            (b"MSETNX a 1 b 2\r\n", b":1\r\n", &[b"MSET", b"a", b"1", b"b", b"2"]),
            (b"HSETNX h f v\r\n", b":1\r\n", &[b"HSET", b"h", b"f", b"v"]),
            (b"RENAMENX a b\r\n", b":1\r\n", &[b"RENAME", b"a", b"b"]),
            (b"LPUSHX l x y\r\n", b":3\r\n", &[b"LPUSH", b"l", b"x", b"y"]),
            (b"RPUSHX l x\r\n", b":2\r\n", &[b"RPUSH", b"l", b"x"]),
            (b"PEXPIRE k 500 GT\r\n", b":1\r\n", &[b"PEXPIRE", b"k", b"500"]),
            (b"EXPIREAT k 99999999999 NX\r\n", b":1\r\n", &[b"EXPIREAT", b"k", b"99999999999"]),
        ];
        for &(raw, reply, want) in cases {
            assert_eq!(journaled(raw, reply), resp(want), "{}", raw.escape_ascii());
        }
        let mut smove = resp(&[b"SREM", b"s", b"m"]);
        smove.extend(resp(&[b"SADD", b"d", b"m"]));
        assert_eq!(journaled(b"SMOVE s d m\r\n", b":1\r\n"), smove);
        // condition non remplie : rien
        for (raw, reply) in [
            (&b"SET k v NX\r\n"[..], &b"$-1\r\n"[..]),
            (b"SETNX k v\r\n", b":0\r\n"),
            (b"MSETNX a 1\r\n", b":0\r\n"),
            (b"RENAMENX a b\r\n", b":0\r\n"),
            (b"LPUSHX l x\r\n", b":0\r\n"),
            (b"EXPIRE k 5 XX\r\n", b":0\r\n"),
            (b"SMOVE s d m\r\n", b":0\r\n"),
            (b"SET k v XX\r\n", b"-ERR x\r\n"),
        ] {
            assert!(journaled(raw, reply).is_empty(), "{}", raw.escape_ascii());
        }
        // échéance déjà passée : la clé a été supprimée → DEL (horloge du test : 1 s)
        for raw in [
            &b"EXPIRE k -1\r\n"[..],
            b"EXPIRE k 0 NX\r\n",
            b"PEXPIREAT k 500\r\n",
            b"EXPIREAT k 1 GT\r\n",
            b"GETEX k EXAT 1\r\n",
            b"GETEX k PXAT 1\r\n",
        ] {
            assert_eq!(journaled(raw, b":1\r\n"), resp(&[b"DEL", b"k"]), "{}", raw.escape_ascii());
        }
        assert!(journaled(b"EXPIRE k -1\r\n", b":0\r\n").is_empty(), "clé absente");
        assert!(journaled(b"GETEX k EXAT 1\r\n", b"$-1\r\n").is_empty(), "clé absente");
        // échéance future : telle quelle (sans option)
        assert_eq!(journaled(b"EXPIREAT k 99999999999\r\n", b":1\r\n"), resp(&[b"EXPIREAT", b"k", b"99999999999"]));
        assert_eq!(journaled(b"GETEX k EX 10\r\n", b"$1\r\nv\r\n"), b"GETEX k EX 10\r\n");
        assert!(journaled(b"GETEX k\r\n", b"$1\r\nv\r\n").is_empty(), "lecture");
        assert_eq!(journaled(b"LPUSH l x\r\n", b":1\r\n"), b"LPUSH l x\r\n");
    }

    /// Un AOF écrit avant la réécriture des conditions (formes conditionnelles
    /// telles quelles) se relit.
    #[test]
    fn old_conditional_forms_replay() {
        let mut art = OxidArt::new();
        let old: &[u8] = b"SET a 1\r\nSETNX b 1\r\nMSETNX c 1\r\nHSETNX h f 1\r\nRENAMENX a a2\r\n\
            EXPIRE b 500 NX\r\nSET k v NX\r\nGETEX k\r\nRPUSH l x\r\nRPUSHX l y\r\nSADD s m\r\nSMOVE s d m\r\n\
            EXPIRE c -1\r\nDEL zz\r\n";
        apply(&mut art, old).unwrap();
        let mut client = Client::new();
        client.authed = true;
        let mut q = |c: &[u8]| {
            let Parse::Done(cmd, _) = Cmd::parse(c) else { panic!() };
            let mut out = Vec::new();
            let _ = execute_into(cmd, &mut art, &mut client, &mut out);
            out
        };
        assert_eq!(q(b"GET a2\r\n"), b"$1\r\n1\r\n");
        assert_eq!(q(b"EXISTS c\r\n"), b":0\r\n");
        assert_eq!(q(b"LLEN l\r\n"), b":2\r\n");
        assert_eq!(q(b"SCARD d\r\n"), b":1\r\n");
    }

    #[test]
    fn spop_reply_parsing() {
        let mut m = Vec::new();
        assert!(spop_members(b"$3\r\nabc\r\n", &mut m));
        assert_eq!(m, vec![b"abc".as_slice()]);
        m.clear();
        assert!(spop_members(b"*2\r\n$1\r\na\r\n$2\r\nbc\r\n", &mut m));
        assert_eq!(m, vec![b"a".as_slice(), b"bc".as_slice()]);
        m.clear();
        assert!(spop_members(b"$-1\r\n", &mut m) && m.is_empty());
        assert!(spop_members(b"*0\r\n", &mut m) && m.is_empty());
        assert!(!spop_members(b"*2\r\n$1\r\na\r\n", &mut m));
    }
}
