c='radixox/src/server.rs'
s=open(c).read()
def r(a,b,n=1):
    global s
    assert s.count(a)==n,(s.count(a),a)
    s=s.replace(a,b)
r('''    /// Signal d'arrêt reçu (`true` : save à l'arrêt) : traité en fin de récolte.
    stop: Option<bool>,
}
''','''    /// Signal d'arrêt reçu (`true` : save à l'arrêt) : traité en fin de récolte.
    stop: Option<bool>,
    /// Un `close` de slot a été écrit en SQ depuis le dernier [`Server::settle_closes`].
    close_queued: bool,
}

/// Échec passager d'`io_uring_enter` : signal, CQ débordée, ou mémoire du noyau qui manque
/// un instant (`EAGAIN`). Rien n'est perdu, les SQE restent en file pour l'appel suivant ;
/// s'arrêter là couperait tous les clients.
fn transient(e: Errno) -> bool {
    [Errno::TIME, Errno::INTR, Errno::BUSY, Errno::AGAIN].contains(&e)
}
''')
r('''                    tune_socket(fd);
                    let res = self.ring.register_files_update(slot, &[fd]);
''','''                    tune_socket(fd);
                    self.settle_closes()?;
                    let res = self.ring.register_files_update(slot, &[fd]);
''',2)
r('''                Op::Close { slot } => Sqe::close(Target::Fixed(slot)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CLOSE, slot)),
''','''                Op::Close { slot } => {
                    self.close_queued = true;
                    Sqe::close(Target::Fixed(slot)).flags(sqf::SKIP_SUCCESS).user_data(ud(K_CLOSE, slot))
                }
''')
r('''    /// Place pour `n` SQE consécutives (une chaîne liée) sans soumission entre.
    /// Recv d'une''','''    /// Recv d'une''')
r('''    fn reserve_sqes(&mut self''','''    /// Soumet la SQ sans attendre ; un échec passager laisse les SQE en file.
    fn submit(&self) -> Result<()> {
        match self.ring.submit() {
            Err(e) if !transient(e) => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Avant de poser un fichier dans un slot : les `close` écrits en SQ sont exécutés. La
    /// pose est immédiate (`register`), un `close` du même slot encore en file (connexion
    /// finie puis accept dans la même récolte) fermerait la nouvelle connexion.
    fn settle_closes(&mut self) -> Result<()> {
        if self.close_queued {
            while !self.ring.sq_is_empty() {
                self.submit()?;
            }
            self.close_queued = false;
        }
        Ok(())
    }

    /// Place pour `n` SQE consécutives (une chaîne liée) sans soumission entre.
    fn reserve_sqes(&mut self''')
r('''            self.ring.submit_and_wait(1)?;
''','''            if let Err(e) = self.ring.submit_and_wait(1)
                && !transient(e)
            {
                return Err(e.into());
            }
''')
r('self.ring.submit()?;','self.submit()?;',5)
r('''![Errno::TIME, Errno::INTR, Errno::BUSY].contains(&e)''','''!transient(e)''')
r('''        stop: None,
    };''','''        stop: None,
        close_queued: false,
    };''')
open(c,'w').write(s)

c='radixox-lib/src/sys.rs'
s=open(c).read()
r('''/// `mmap` anonyme, privé, lecture-écriture ; `noreserve` : rien n'est engagé avant d'être
/// touché (`MAP_NORESERVE`).
''','''/// Au-delà, une plage est une réservation virtuelle : hors des core dumps.
const NO_DUMP_MIN: usize = 256 << 20;

/// `mmap` anonyme, privé, lecture-écriture ; `noreserve` : rien n'est engagé avant d'être
/// touché (`MAP_NORESERVE`).
///
/// Les réservations (≥ [`NO_DUMP_MIN`]) sont exclues des core dumps : le noyau y écrit aussi
/// les pages jamais touchées, et un crash passait des minutes à pousser ~390 Gio de zéros
/// dans `systemd-coredump`, le port toujours pris et les clients figés. Piles et registres
/// restent dans le core.
''')
r('''    unsafe { mm::mmap_anonymous(null_mut(), len, ProtFlags::READ | ProtFlags::WRITE, flags) }.map(|p| p.cast())
}

/// # Safety
/// `[p, p + len)` est une plage mappée par nous, plus utilisée.''','''    let p = unsafe { mm::mmap_anonymous(null_mut(), len, ProtFlags::READ | ProtFlags::WRITE, flags) }?.cast();
    if len >= NO_DUMP_MIN {
        // SAFETY: plage à nous ; ne change que le contenu d'un core dump.
        unsafe { advise(p, len, Advice::LinuxDontDump) };
    }
    Ok(p)
}

/// # Safety
/// `[p, p + len)` est une plage mappée par nous, plus utilisée.''')
r('''fn environ() -> &'static [u8] {''','''/// Environnement donné par le noyau au point d'entrée (binaire sans libc) : plus besoin de
/// `/proc/self/environ`, illisible sans `/proc` ou quand le processus n'est pas « dumpable »
/// (binaire avec `setcap`, ou sans droit de lecture). Toute la configuration, mot de passe
/// compris, y était alors ignorée en silence. Sans effet si l'environnement est déjà lu.
///
/// # Safety
/// `sp` : pile initiale du processus (`argc`, `argv`, 0, `envp`, 0), jamais réécrite.
pub unsafe fn init_env_from_stack(sp: *const usize) {
    if ENV_STATE.compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire).is_err() {
        return;
    }
    // SAFETY: disposition de l'ABI ; le noyau pose les chaînes `NOM=valeur\\0` bout à bout.
    unsafe {
        let mut e = sp.add(1 + *sp + 1) as *const *const core::ffi::c_char;
        let first = *e;
        let mut end = first;
        while !(*e).is_null() {
            end = (*e).add(core::ffi::CStr::from_ptr(*e).count_bytes() + 1);
            e = e.add(1);
        }
        ENV_PTR.store(first as usize, Ordering::Relaxed);
        ENV_LEN.store(end as usize - first as usize, Ordering::Relaxed);
    }
    ENV_STATE.store(2, Ordering::Release);
}

fn environ() -> &'static [u8] {''')
open(c,'w').write(s)

c='radixox/src/bin/shared/nostd_rt.rs'
s=open(c).read()
r('''// Rien à lire : l'environnement vient de `/proc/self/environ` (`radixox_lib::sys::env`).
// `rbp`''','''// Cette adresse est passée à `start`, qui y prend l'environnement.
// `rbp`''')
r('''    "xor ebp, ebp",
    "and rsp, -16",''','''    "xor ebp, ebp",
    "mov rdi, rsp",
    "and rsp, -16",''')
r('''extern "C" fn start() -> ! {
    init_tls();''','''extern "C" fn start(sp: *const usize) -> ! {
    // SAFETY: pile initiale, donnée par `_start` ; personne n'y réécrit.
    unsafe { radixox_lib::sys::init_env_from_stack(sp) };
    init_tls();''')
open(c,'w').write(s)
