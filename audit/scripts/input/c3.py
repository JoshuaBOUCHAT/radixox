import sys
def sub(p,a,b):
    s=open(p).read(); assert s.count(a)==1,(p,s.count(a),a[:70]); open(p,'w').write(s.replace(a,b))
A='radixox/src/exec/aof.rs'; F='radixox/src/fs.rs'; T='radixox/src/exec/fs_task.rs'; D='radixox/src/direct.rs'
def c3():
    sub(A,"        let (end, how, blocks) = replay_segment(art, &path, &mut cur)?;\n","        settle_on_disk(&path)?;\n        let (end, how, blocks) = replay_segment(art, &path, &mut cur)?;\n")
    sub(A,"// ── Reprise (§9) ─","""/// Le segment sera relu du disque, pas du cache de pages. Après une écriture en échec
/// (EIO), le noyau garde en cache des pages propres que le disque n'a pas : le processus
/// arrêté par `always` les relirait, y ajouterait des blocs accusés, et une coupure
/// perdrait tout ce qui suit le trou. Ce qui n'est pas encore écrit (`kill -9`) l'est
/// d'abord.
fn settle_on_disk(path: &str) -> error::Result<()> {
    let f = fs::open_read(path)?;
    rustix::fs::fdatasync(&f).map_err(|e| Error::from(e).ctx(path))?;
    fs::forget_cache(&f, 0, 0);
    Ok(())
}

// ── Reprise (§9) ─""")
def c4():
    sub(F,"""/// `dir` et ses parents, comme `mkdir -p`.
""","""/// `dir` et ses parents, comme `mkdir -p` ; chaque dossier créé est rendu durable (fsync
/// de celui qui le contient).
""")
    sub(F,"""            Ok(()) | Err(Errno::EXIST) => {}
""","""            Ok(()) => sync_dir(match dir[..end].rfind('/') {
                Some(0) => "/",
                Some(i) => &dir[..i],
                None => ".",
            })?,
            Err(Errno::EXIST) => {}
""")
def c5():
    sub(T,"    /// Première erreur : numéro d'étape et `errno`.","""    /// Un renommage a été fait (la suite a pu échouer après) : le nouveau nom est peut-être
    /// déjà sur le disque.
    pub fn renamed(&self) -> bool {
        self.steps[..self.pc].iter().any(|s| matches!(s, Step::Rename { .. }))
    }

    /// Première erreur : numéro d'étape et `errno`.""")
    sub(A,"""                    // Nouvel essai après le délai d'erreur (la suite recommence
                    // par supprimer un segment à moitié créé).
""","""                    // Nouvel essai après le délai d'erreur (la suite recommence
                    // par supprimer un segment à moitié créé). Manifeste déjà renommé
                    // (fsync du dossier en échec) : le segment y est cité, on n'y touche
                    // plus, l'essai suivant prend un autre numéro.
                    if manifest.is_some() && t.renamed() && let Some(rot) = &mut self.rotation {
                        rot.index += 1;
                    }
""")
    sub(A,"    #[test]\n    fn names_and_replid() {","""    /// fsync du dossier en échec après le renommage du manifeste, puis nouvel essai : à
    /// chaque étape, tous les segments cités existent (avant : le segment cité était
    /// supprimé puis recréé, une coupure entre les deux empêchait de redémarrer).
    #[test]
    fn rotation_retry_never_unlinks_a_cited_segment() {
        let d = std::env::temp_dir().join(format!("radixox-aof-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.to_str().unwrap();
        let mut art = OxidArt::new();
        let res = create(&mut art, dir).unwrap();
        let mut w = AofWriter::open(dir, &res, Fsync::EverySec).unwrap();
        let mut st = super::super::journal::Stream::new(res.cursor);
        w.begin_rewrite(&mut st);
        st.take_closed(&mut w.writing, usize::MAX, u64::MAX);
        w.write_rest_sync().unwrap();
        w.rotation.as_mut().unwrap().synced = true;
        let cited = || Manifest::read(dir).unwrap().unwrap().incrs.iter().all(|n| d.join(n).exists());
        let now = radixox_lib::sys::Instant::now();
        let mut t = w.next_fs(now).unwrap();
        while let Some(step) = t.step() {
            let eio = t.renamed() && matches!(step, super::super::fs_task::StepRef::Fsync { .. });
            let res = if eio { -rustix::io::Errno::IO.raw_os_error() } else { FsTask::exec_blocking(step) };
            t.done(res);
        }
        assert!(t.error().is_some());
        w.fs_done(t, now);
        let later = now + core::time::Duration::from_secs(2);
        let mut t = w.next_fs(later).unwrap();
        while let Some(step) = t.step() {
            let res = FsTask::exec_blocking(step);
            t.done(res);
            assert!(cited(), "segment cité absent pendant le nouvel essai");
        }
        w.fs_done(t, later);
        assert!(w.rotation.is_none() && cited());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_and_replid() {""")
def c6():
    sub(D,"""        let aligned = off & !(BLOCK as u64 - 1);
        let prefix""","""        self.start(fd, off);
        let aligned = off & !(BLOCK as u64 - 1);
        let prefix""")
    sub(D,"""        let total = len.next_multiple_of(BLOCK);
""","""        self.start(fd, off);
        let total = len.next_multiple_of(BLOCK);
""")
    sub(D,"    /// Prépare l'écriture de `data` à `off`","""    /// Écriture au début d'un fichier : la fin retenue sous ce numéro est celle d'un autre
    /// fichier, fermé depuis (segment précédent de l'AOF). Gardée, plus lointaine que celle
    /// du nouveau, elle ne serait pas remplacée : une relecture bloquante du disque à chaque
    /// écriture, et une fausse taille pour [`take_end`](Self::take_end).
    fn start(&mut self, fd: RawFd, off: u64) {
        if off == 0 {
            self.tails.remove(&fd);
        }
    }

    /// Prépare l'écriture de `data` à `off`""")
    s=open(D).read(); s+='''
#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fd::AsRawFd;

    #[test]
    fn a_reused_descriptor_forgets_the_previous_file() {
        let f = std::env::temp_dir().join(format!("radixox-direct-{}", std::process::id()));
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&f).unwrap();
        let fd = file.as_raw_fd();
        let mut d = Direct::default();
        let mut write = |off: u64, n: usize| {
            d.prepare(1, fd, off, &vec![b'x'; n]).expect("O_DIRECT");
            d.complete(1, (off as usize % BLOCK + n).next_multiple_of(BLOCK) as i32).unwrap();
            d.tails.get(&fd).map(|t| (t.end, t.bytes.len()))
        };
        assert_eq!(write(0, 10_000), Some((10_000, 10_000 % BLOCK)));
        // même numéro, nouveau fichier : sa fin remplace l'ancienne, pourtant plus lointaine
        assert_eq!(write(0, 100), Some((100, 100)));
        assert_eq!(write(100, 50), Some((150, 150)));
        let _ = std::fs::remove_file(&f);
    }
}
'''; open(D,'w').write(s)
for x in sys.argv[1:]: globals()[x]()
