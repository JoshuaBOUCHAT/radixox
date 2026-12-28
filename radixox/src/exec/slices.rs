//! Réponse en liste de tranches (DURABILITY_DESIGN.md §17.7) : un tampon de taille fixe
//! rempli par les deux bouts. Depuis le début, les octets recopiés (en-têtes, petites
//! valeurs) ; depuis la fin, en sens inverse, un descripteur par grosse valeur, laissée dans
//! la base et tenue par clone. Les deux bouts se touchent : réponse annulée. La mémoire
//! neuve d'une réponse est donc bornée d'avance, et rien ne bouge jamais.
//!
//! Qui recompose (le noyau par iovec, ou une recopie dans le tampon d'envoi) est le choix de
//! l'envoi, tranche par tranche.
//!
//! Sans `maxmemory`, avec des workers d'I/O : mêmes tranches, mais le tampon grandit pendant
//! la construction (rien ne pointe encore dedans) au lieu d'annuler la réponse.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::Cell;
use core::mem::{MaybeUninit, size_of};

use super::{BIG_REPLY_IO, BIG_REPLY_MAXMEM, Tail, put_tail, tail_on};
use crate::mono::Mono;
use radixox_lib::shared_byte::SharedByte;

/// Valeur référencée à partir de cette taille, recopiée en dessous. Séparé du seuil d'envoi
/// (`conn::COPY_MAX`) : ici, on ne décide que de la place prise dans le tampon.
pub const REF_MIN: usize = 512;

/// Deux tranches : les octets recopiés jusqu'à `end`, puis `val`.
struct Desc {
    val: SharedByte,
    end: u32,
}

/// Octets pris dans le tampon par une valeur référencée, hors en-tête.
pub const DESC: usize = size_of::<Desc>();

pub struct Slices {
    /// Jamais lu comme des `Desc` au-delà des `refs` derniers ; ne grandit que si `grows`.
    buf: Vec<MaybeUninit<Desc>>,
    /// Sans borne : un tampon trop petit est agrandi, jamais une réponse annulée (sauf si ses
    /// octets recopiés dépassent un `u32`).
    grows: bool,
    /// Octets recopiés, depuis le début de `buf`.
    copied: usize,
    /// Descripteurs, depuis la fin de `buf`.
    refs: usize,
    /// Octets des valeurs référencées.
    pinned: usize,
    /// Les deux bouts se sont touchés : ne contient plus rien, n'accepte plus rien.
    full: bool,
    /// Lecture : tranche en cours (paire : octets recopiés ; impaire : valeur), octets déjà
    /// pris dedans. Les valeurs des tranches passées sont déjà relâchées.
    at: usize,
    off: usize,
    /// Octets pas encore lus.
    left: usize,
}

impl Slices {
    /// Tampon de `cap` octets, arrondis vers le bas à un descripteur.
    pub fn new(cap: usize) -> Self {
        debug_assert!(cap <= u32::MAX as usize);
        let mut buf = Vec::with_capacity(cap / DESC);
        // SAFETY: des `MaybeUninit` n'ont pas besoin d'être écrits.
        unsafe { buf.set_len(cap / DESC) };
        Self { buf, copied: 0, refs: 0, pinned: 0, full: false, at: 0, off: 0, left: 0, grows: false }
    }

    /// Tampon qui grandit au besoin, `cap` octets pour commencer.
    pub fn growing(cap: usize) -> Self {
        let mut s = Self::new(cap);
        s.grows = true;
        s
    }

    /// Place entre les deux bouts.
    fn room(&self) -> usize {
        self.buf.len() * DESC - self.refs * DESC - self.copied
    }

    /// `n` octets à prendre ; `false` : ils ne tiennent pas, la réponse est annulée.
    fn take(&mut self, n: usize) -> bool {
        if !self.full && n > self.room() && !self.grow(n) {
            self.release();
            self.full = true;
        }
        !self.full
    }

    /// Double le tampon, au moins de quoi prendre `n` octets de plus ; `false` : il est borné.
    #[cold]
    fn grow(&mut self, n: usize) -> bool {
        if !self.grows || self.copied + n > u32::MAX as usize {
            return false;
        }
        self.resize((2 * self.buf.len()).max((self.copied + n).div_ceil(DESC) + self.refs));
        true
    }

    /// Recopie `b`.
    pub fn push(&mut self, b: &[u8]) {
        if !self.take(b.len()) {
            return;
        }
        // SAFETY: `b.len()` octets libres après `copied` (`take`) ; `b` est hors du tampon,
        // emprunté en exclusif.
        unsafe {
            let to = self.buf.as_mut_ptr().cast::<u8>().add(self.copied);
            core::ptr::copy_nonoverlapping(b.as_ptr(), to, b.len());
        }
        self.copied += b.len();
        self.left += b.len();
    }

    /// Bulk string recopiée.
    pub fn push_bulk(&mut self, b: &[u8]) {
        self.push_header(b.len());
        self.push(b);
        self.push(b"\r\n");
    }

    /// Bulk string : `v` référencée à partir de [`REF_MIN`] ([`BIG_REPLY_IO`] sans borne),
    /// recopiée en dessous.
    pub fn push_value(&mut self, v: &SharedByte) {
        if v.len() < if self.grows { BIG_REPLY_IO } else { REF_MIN } {
            return self.push_bulk(v);
        }
        self.push_header(v.len());
        if !self.take(DESC) {
            return;
        }
        self.refs += 1;
        let i = self.buf.len() - self.refs;
        self.buf[i].write(Desc { val: v.clone(), end: self.copied as u32 });
        self.pinned += v.len();
        self.left += v.len();
        self.push(b"\r\n");
    }

    fn push_header(&mut self, len: usize) {
        // `$` + 20 chiffres + `\r\n`
        let mut h = [0u8; 23];
        let mut i = h.len() - 2;
        h[i..].copy_from_slice(b"\r\n");
        let mut n = len;
        loop {
            i -= 1;
            h[i] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        i -= 1;
        h[i] = b'$';
        self.push(&h[i..]);
    }

    /// Les deux bouts se sont touchés : réponse à remplacer par une erreur.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Octets des valeurs référencées (une clé répétée compte à chaque fois).
    pub fn pinned(&self) -> usize {
        self.pinned
    }

    /// Rend un tampon presque vide : la réponse passe dans un tampon à sa taille. Avant tout
    /// envoi : rien ne pointe encore dedans.
    pub fn shrink(&mut self) {
        let used = self.copied.div_ceil(DESC) + self.refs;
        if self.full || self.at + self.off > 0 || used * SHRINK > self.buf.len() {
            return;
        }
        self.resize(used);
    }

    /// Même contenu dans un tampon de `len` descripteurs, assez grand pour lui. Avant tout
    /// envoi : rien ne pointe encore dedans.
    fn resize(&mut self, len: usize) {
        debug_assert!(self.at + self.off == 0 && self.copied.div_ceil(DESC) + self.refs <= len);
        let mut buf = Vec::<MaybeUninit<Desc>>::with_capacity(len);
        // SAFETY: mêmes octets aux deux bouts du nouveau tampon, assez grand pour les deux ;
        // les descripteurs changent de place, l'ancien tampon ne les relâche pas (`MaybeUninit`).
        unsafe {
            buf.set_len(len);
            let (from, to) = (self.buf.as_ptr(), buf.as_mut_ptr());
            core::ptr::copy_nonoverlapping(from.cast::<u8>(), to.cast::<u8>(), self.copied);
            core::ptr::copy_nonoverlapping(from.add(self.buf.len() - self.refs), to.add(len - self.refs), self.refs);
        }
        self.buf = buf;
    }

    /// Octets pris dans le tampon.
    pub fn own_bytes(&self) -> usize {
        self.copied + self.refs * DESC
    }

    /// Capacité du tampon.
    pub fn capacity(&self) -> usize {
        self.buf.len() * DESC
    }

    /// Valeurs encore tenues (audit du GC).
    pub fn held(&self) -> impl Iterator<Item = &SharedByte> {
        (self.at / 2..self.refs).map(|i| &self.desc(i).val)
    }

    /// Octets pas encore lus.
    pub fn len(&self) -> usize {
        self.left
    }

    pub fn is_empty(&self) -> bool {
        self.left == 0
    }

    fn desc(&self, i: usize) -> &Desc {
        debug_assert!(i < self.refs);
        // SAFETY: écrit par `push_value` ; relâché seulement une fois `at` passé.
        unsafe { self.buf[self.buf.len() - 1 - i].assume_init_ref() }
    }

    /// Tranche `k`, entière (au plus `2 * refs`).
    fn piece(&self, k: usize) -> &[u8] {
        let i = k / 2;
        if k % 2 == 1 {
            return self.desc(i).val.as_slice();
        }
        // `end` d'un descripteur déjà relâché reste lisible (seul `val` est rendu)
        let end = |i: usize| unsafe { (*self.buf[self.buf.len() - 1 - i].as_ptr()).end as usize };
        let from = if i == 0 { 0 } else { end(i - 1) };
        let to = if i < self.refs { end(i) } else { self.copied };
        // SAFETY: `from <= to <= copied`, octets écrits par `push`.
        unsafe { core::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>().add(from), to - from) }
    }

    /// Tranches pas encore lues, dans l'ordre, aucune vide.
    pub fn pieces(&self) -> impl Iterator<Item = &[u8]> {
        let last = if self.full { 0 } else { 2 * self.refs + 1 };
        (self.at..last)
            .map(|k| if k == self.at { &self.piece(k)[self.off..] } else { self.piece(k) })
            .filter(|p| !p.is_empty())
    }

    /// `n` octets lus : les valeurs passées sont relâchées tout de suite, pas à la fin de la
    /// réponse.
    pub fn advance(&mut self, mut n: usize) {
        debug_assert!(n <= self.left);
        self.left -= n;
        while self.at <= 2 * self.refs {
            let rest = self.piece(self.at).len() - self.off;
            if n < rest {
                self.off += n;
                return;
            }
            n -= rest;
            self.off = 0;
            if self.at % 2 == 1 {
                self.drop_value(self.at / 2);
            }
            self.at += 1;
        }
    }

    fn drop_value(&mut self, i: usize) {
        let k = self.buf.len() - 1 - i;
        // SAFETY: écrite, et rendue une seule fois : l'appelant avance `at` au-delà.
        unsafe { core::ptr::drop_in_place(&raw mut (*self.buf[k].as_mut_ptr()).val) };
    }

    /// Rend les valeurs encore tenues et le tampon.
    fn release(&mut self) {
        for i in self.at / 2..self.refs {
            self.drop_value(i);
        }
        self.buf = Vec::new();
        (self.copied, self.refs, self.pinned, self.at, self.off, self.left) = (0, 0, 0, 0, 0, 0);
    }
}

impl Drop for Slices {
    fn drop(&mut self) {
        self.release();
    }
}

/// Tampon d'une réponse au plus, même si `maxmemory` permet plus.
const BUF_MAX: usize = 16 << 20;
/// Le tampon d'une réponse ne prend pas plus de `1 / BUF_SHARE` du budget de sortie. Restent
/// la mémoire de travail ([`work_max`]) et la réserve ordinaire de la connexion.
const BUF_SHARE: usize = 2;
/// Et au moins : ce qui était dans `out` au passage en tranches (`BIG_REPLY_MAXMEM`), et
/// autant pour la suite. La réserve ordinaire d'une connexion couvre cette taille.
const BUF_MIN: usize = 2 * BIG_REPLY_MAXMEM;
/// Valeurs référencées par une réponse : au plus `maxmemory / REFS_SHARE`. Elles sont déjà au
/// registre ; le plafond ne vise que le client lent, qui empêche de les rendre.
const REFS_SHARE: u64 = 4;
/// Place d'un élément recopié au plus (`$511\r\n`, la valeur, `\r\n`) ; un élément référencé
/// en prend moins.
pub const ITEM_MAX: usize = REF_MIN + 16;
/// Place d'un élément au moins (`$0\r\n\r\n`).
pub const ITEM_MIN: usize = 6;
/// Un tampon rempli à moins de `1 / SHRINK` est rendu et sa réponse recopiée au plus juste.
const SHRINK: usize = 4;
/// Tampon sans borne au départ, en plus de ce qui y passe tout de suite.
const GROW_START: usize = 1 << 10;

static BUF: Mono<Cell<usize>> = Mono::new(Cell::new(BUF_MAX));
static REFS: Mono<Cell<usize>> = Mono::new(Cell::new(usize::MAX));

/// Plafonds d'une réponse, d'après la configuration.
pub fn set_limits(maxmemory: u64, output_budget: usize, client_limit: usize) {
    BUF.set((output_budget / BUF_SHARE).clamp(BUF_MIN, BUF_MAX));
    let refs = if maxmemory == 0 { u64::MAX } else { maxmemory / REFS_SHARE };
    REFS.set((refs.min(usize::MAX as u64) as usize).min(client_limit));
}

/// Réponse bornée : sous `maxmemory`, pour un client (pas un rejeu, qui doit tout exécuter).
#[inline]
pub fn bounded() -> bool {
    super::strict() && tail_on()
}

/// Plus grand tampon de réponse.
pub fn buf_max() -> usize {
    BUF.get()
}

/// Mémoire de travail d'une commande au plus (listes temporaires, réponse recopiée).
pub fn work_max() -> usize {
    BUF.get() / 2
}

/// Page de la famille SCAN sous `maxmemory`, en octets.
pub fn page_max() -> usize {
    if bounded() { BUF.get() / 16 } else { usize::MAX }
}

/// Tampon de `items` éléments d'au plus `item` octets recopiés chacun.
pub fn buf_for(items: usize, item: usize) -> usize {
    items.saturating_mul(item).saturating_add(BUF_MIN).min(BUF.get())
}

/// Place à réserver en plus de la réserve ordinaire de la connexion : tampon de `buf` octets
/// (et sa recopie au plus juste), `work` octets de travail ; 0 si l'ordinaire suffit.
pub fn reserve_for(buf: usize, work: usize) -> usize {
    if buf + work <= BUF_MIN + BIG_REPLY_MAXMEM { 0 } else { buf + (buf / SHRINK).max(work) }
}

/// Octets d'une bulk string de `len` octets, hors contenu : `$len\r\n` et `\r\n`.
fn bulk_frame(len: usize) -> usize {
    5 + len.checked_ilog10().map_or(1, |l| l as usize + 1)
}

/// Une réponse de ces éléments (longueurs) tient, sans rien construire.
#[derive(Default)]
pub struct Fits {
    own: usize,
    refs: usize,
}

impl Fits {
    pub fn add(&mut self, len: usize) {
        self.own += bulk_frame(len) + if len < REF_MIN { len } else { DESC };
        self.refs += if len < REF_MIN { 0 } else { len };
    }

    /// Élément recopié quelle que soit sa taille.
    pub fn add_copied(&mut self, len: usize) {
        self.own += bulk_frame(len) + len;
    }

    pub fn ok(&self) -> bool {
        self.own + 32 <= BUF.get() && self.refs <= REFS.get()
    }
}

/// Réponse en construction. Sans `maxmemory` : tout va dans `out`. Avec : dans `out` jusqu'à
/// [`BIG_REPLY_MAXMEM`] (le cas courant), puis en tranches ([`Slices`]). Avec des workers
/// d'I/O, en tranches dès la première valeur de [`BIG_REPLY_IO`] octets.
pub struct Reply<'a> {
    out: &'a mut Vec<u8>,
    start: usize,
    /// `out` ne grandit pas au-delà : sans borne, `usize::MAX` ; en tranches, 0.
    limit: usize,
    /// Une valeur de cette taille fait passer la réponse en tranches.
    ref_min: usize,
    /// Taille du tampon de tranches, s'il en faut un : ce que la commande a réservé.
    cap: usize,
    slices: Option<Box<Slices>>,
}

impl<'a> Reply<'a> {
    /// `cap` : tampon de tranches, réservé avant d'exécuter (`exec::reply_need`).
    pub fn new(out: &'a mut Vec<u8>, cap: usize) -> Self {
        let start = out.len();
        let limit = if bounded() { start + BIG_REPLY_MAXMEM } else { usize::MAX };
        let ref_min = if super::by_ref() { BIG_REPLY_IO } else { usize::MAX };
        Self { start, limit, ref_min, out, cap: cap.max(BUF_MIN), slices: None }
    }

    /// Collection entière de `n` éléments, lue d'une seule exécution (atomique). Sa taille
    /// n'est pas connue avant d'exécuter : premier essai dans le tampon ordinaire, sans rien
    /// réserver ; s'il est trop petit, le cœur réserve la place et la relit en entier
    /// ([`with_room`]). `None` : elle ne peut pas tenir (déjà répondu).
    pub fn whole(out: &'a mut Vec<u8>, n: usize) -> Option<Self> {
        let cap = if ROOM.get() { BUF.get() } else { BUF_MIN };
        if bounded() && n.saturating_mul(ITEM_MIN) > cap {
            refuse_or_ask(out);
            return None;
        }
        let mut r = Self::new(out, cap);
        r.array(n);
        Some(r)
    }

    /// Dans `out`, s'il reste de la place pour `n` octets ; sinon passe en tranches.
    #[inline(always)]
    fn in_out(&mut self, n: usize) -> bool {
        if self.out.len() + n <= self.limit {
            return true;
        }
        if self.slices.is_none() {
            self.spill();
        }
        false
    }

    #[cold]
    fn spill(&mut self) {
        let mut s = Box::new(if bounded() { Slices::new(self.cap) } else { Slices::growing(self.out.len() - self.start + GROW_START) });
        s.push(&self.out[self.start..]);
        self.out.truncate(self.start);
        self.slices = Some(s);
        self.limit = 0;
    }

    fn slices(&mut self) -> &mut Slices {
        self.slices.as_mut().expect("réponse en tranches")
    }

    pub fn array(&mut self, n: usize) {
        if self.in_out(24) {
            return radixox_lib::shared_frame::encode_array_len(self.out, n);
        }
        let mut h = Vec::with_capacity(24);
        radixox_lib::shared_frame::encode_array_len(&mut h, n);
        self.slices().push(&h);
    }

    #[inline]
    pub fn raw(&mut self, b: &[u8]) {
        if self.in_out(b.len()) {
            return self.out.extend_from_slice(b);
        }
        self.slices().push(b);
    }

    /// Bulk string, recopiée quelle que soit sa taille.
    #[inline]
    pub fn bulk(&mut self, b: &[u8]) {
        if self.in_out(b.len() + 24) {
            return radixox_lib::shared_frame::encode_bulk(self.out, b);
        }
        self.slices().push_bulk(b);
    }

    /// Bulk string d'une valeur de la base : référencée si elle est grosse et que la réponse
    /// est en tranches.
    #[inline]
    pub fn value(&mut self, v: &SharedByte) {
        if v.len() >= self.ref_min {
            if self.slices.is_none() {
                self.spill();
            }
        } else if self.in_out(v.len() + 24) {
            return radixox_lib::shared_frame::encode_bulk(self.out, v);
        }
        self.slices().push_value(v);
    }

    #[inline]
    pub fn int(&mut self, n: i64) {
        if self.in_out(40) {
            return super::encode_int_bulk(self.out, n);
        }
        let mut h = Vec::with_capacity(40);
        super::encode_int_bulk(&mut h, n);
        self.slices().push(&h);
    }

    /// Score d'un ZSet, en bulk string.
    pub fn score(&mut self, v: f64) {
        if self.in_out(48) {
            return oxidart::zset::push_score_bulk(self.out, v);
        }
        let mut h = Vec::with_capacity(48);
        oxidart::zset::push_score_bulk(&mut h, v);
        self.slices().push(&h);
    }

    /// Champ ou valeur d'un Hash.
    pub fn field(&mut self, v: oxidart::hcommand::FieldVal<'_>) {
        use oxidart::hcommand::FieldVal;
        match v {
            FieldVal::Shared(v) => self.value(v),
            FieldVal::Packed(v) => self.bulk(v),
        }
    }

    /// Trop grosse : inutile de continuer, `finish` répondra l'erreur.
    #[inline]
    pub fn over(&self) -> bool {
        // sans borne : la limite de sortie du client ferme la connexion, comme sans tranches
        self.slices.as_ref().is_some_and(|s| s.is_full() || !s.grows && s.pinned() > REFS.get())
    }

    pub fn finish(mut self) {
        if self.over() {
            return self.out.extend_from_slice(TOO_BIG);
        }
        self.put();
    }

    /// Fin d'une réponse [`whole`](Self::whole) : ne tient pas sans réserve, rien d'écrit et
    /// demande de place ([`take_need`]) ; ne tient pas du tout, refus.
    pub fn finish_whole(mut self) {
        if !self.over() {
            self.put();
        } else {
            refuse_or_ask(self.out);
        }
    }

    fn put(&mut self) {
        if let Some(mut s) = self.slices.take() {
            s.shrink();
            put_tail(Tail::Slices(s));
        }
    }
}

impl oxidart::zset::ZEmit for &mut Reply<'_> {
    #[inline]
    fn member(&mut self, m: &[u8]) {
        self.bulk(m);
    }
    #[inline]
    fn score(&mut self, f: f64) {
        Reply::score(self, f);
    }
    #[inline]
    fn more(&self) -> bool {
        !self.over()
    }
}

/// La place d'un tampon entier est réservée pour la commande en cours.
static ROOM: Mono<Cell<bool>> = Mono::new(Cell::new(false));
/// La dernière lecture de collection n'a rien répondu : il lui faut cette place.
static NEED: Mono<Cell<bool>> = Mono::new(Cell::new(false));

fn refuse_or_ask(out: &mut Vec<u8>) {
    if ROOM.get() || !bounded() {
        too_big(out);
    } else {
        NEED.set(true);
    }
}

/// `f` avec la place d'un tampon entier.
pub fn with_room<R>(f: impl FnOnce() -> R) -> R {
    ROOM.set(true);
    let r = f();
    ROOM.set(false);
    r
}

/// La dernière lecture attend de la place ([`take_need`] la prend).
#[inline]
pub fn needs() -> bool {
    NEED.get()
}

/// La commande n'a rien répondu et attend de la place : à relire entière dans [`with_room`].
pub fn take_need() -> bool {
    NEED.replace(false)
}

/// Réponse refusée, si rien n'a été fait.
pub fn too_big(out: &mut Vec<u8>) {
    out.extend_from_slice(TOO_BIG);
}

pub const TOO_BIG: &[u8] = b"-ERR reply too large under maxmemory, split the command into smaller ones\r\n";

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn read(s: &Slices) -> Vec<u8> {
        s.pieces().flat_map(|p| p.iter().copied()).collect()
    }

    fn bulk(b: &[u8]) -> Vec<u8> {
        let mut v = std::format!("${}\r\n", b.len()).into_bytes();
        v.extend_from_slice(b);
        v.extend_from_slice(b"\r\n");
        v
    }

    /// Sans borne : mêmes octets qu'une réponse recopiée, valeurs tenues puis rendues.
    #[test]
    fn growing_keeps_everything() {
        let small = SharedByte::from_slice(&[b's'; BIG_REPLY_IO - 1]);
        let big = SharedByte::from_slice(&[b'b'; BIG_REPLY_IO]);
        let mut s = Slices::growing(0);
        let mut want = Vec::new();
        for i in 0..300 {
            let v = if i % 3 == 0 { &small } else { &big };
            s.push_value(v);
            want.extend_from_slice(&bulk(v));
        }
        assert!(!s.is_full());
        assert_eq!(s.pinned(), 200 * BIG_REPLY_IO);
        assert_eq!(s.len(), want.len());
        assert!(read(&s) == want);
        s.shrink();
        s.advance(want.len() / 2);
        assert!(read(&s) == want[want.len() / 2..]);
        drop(s);
        assert_eq!((small.rc(), big.rc()), (1, 1));
    }

    #[test]
    fn descriptor_is_16_bytes() {
        assert_eq!(DESC, 16);
    }

    /// Valeurs autour du seuil : mêmes octets qu'une réponse recopiée, quelle que soit la
    /// taille des lectures, et chaque valeur relâchée dès qu'elle est passée.
    #[test]
    fn reads_back_whatever_the_steps() {
        let sizes = [0, 1, REF_MIN - 1, REF_MIN, 5000, 3, REF_MIN + 1, REF_MIN, 0];
        let vals: Vec<SharedByte> = sizes.iter().enumerate().map(|(i, &n)| SharedByte::from_slice(vec![b'a' + i as u8; n])).collect();
        let want: Vec<u8> = b"*9\r\n".iter().copied().chain(vals.iter().flat_map(|v| bulk(v))).collect();
        for step in [1, 7, 511, 512, 4096, usize::MAX] {
            let mut s = Slices::new(4096);
            s.push(b"*9\r\n");
            vals.iter().for_each(|v| s.push_value(v));
            assert!(!s.is_full());
            assert_eq!((s.len(), s.pinned()), (want.len(), 5000 + 3 * REF_MIN + 1));
            let mut done = 0;
            while !s.is_empty() {
                assert_eq!(read(&s), want[done..], "pas {step}, à {done}");
                let n = step.min(s.len());
                s.advance(n);
                done += n;
            }
            assert_eq!(done, want.len());
            assert!(vals.iter().all(|v| v.rc() == 1), "pas {step} : valeur encore tenue");
        }
    }

    #[test]
    fn values_are_released_when_dropped_half_read() {
        let v = SharedByte::from_slice(vec![b'x'; 1000]);
        let mut s = Slices::new(4096);
        (0..5).for_each(|_| s.push_value(&v));
        assert_eq!(v.rc(), 6);
        s.advance(2 * bulk(&v).len() + 10);
        assert_eq!(v.rc(), 4, "les deux premières sont rendues, la troisième est en cours");
        drop(s);
        assert_eq!(v.rc(), 1);
    }

    /// Les deux bouts se touchent : tout est rendu, rien n'est plus accepté. À la limite
    /// exacte, la réponse passe.
    #[test]
    fn cancelled_when_both_ends_meet() {
        let v = SharedByte::from_slice(vec![b'x'; 1000]);
        // `$1000\r\n` + descripteur + `\r\n`
        let one = 7 + DESC + 2;
        let fits = 1600 / one;
        for n in [fits, fits + 1] {
            let mut s = Slices::new(1600);
            (0..n).for_each(|_| s.push_value(&v));
            assert_eq!(s.is_full(), n > fits);
            if s.is_full() {
                assert_eq!((v.rc(), s.len(), s.pinned()), (1, 0, 0));
                s.push_value(&v);
                s.push(b"x");
                assert_eq!((v.rc(), read(&s).len()), (1, 0));
            } else {
                assert_eq!(read(&s), bulk(&v).repeat(n));
            }
        }
        let mut s = Slices::new(32);
        s.push(&[b'x'; 32]);
        assert!(!s.is_full());
        s.push(b"");
        assert!(!s.is_full());
        s.push(b"x");
        assert!(s.is_full());
    }
}
