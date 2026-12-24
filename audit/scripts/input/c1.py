import re
p='radixox/src/exec/aof.rs'; s=open(p).read()
a=s.index("    /// Arrêt : ferme le bloc en cours, écrit tout ce qui reste"); b=s.index("#[cfg(test)]\nmod tests {",a)
s=s[:a]+'''    /// Une écriture ou un fsync du segment est en vol : l'arrêt les attend.
    pub fn op_in_flight(&self) -> bool {
        self.in_flight || self.syncing.is_some()
    }

    /// Arrêt : ferme le bloc en cours, écrit tout ce qui reste et fsync, d'une
    /// traite. Une rotation en cours est menée à son terme d'abord. Rien ne doit
    /// être en vol (la boucle l'attend avant l'arrêt) : une écriture `O_DIRECT`
    /// complétée de zéros pourrait sinon recouvrir la suite. En échec (`SHUTDOWN`
    /// refusé), ce qui n'est pas écrit reste à écrire : le serveur continue.
    pub fn flush_sync(&mut self, stream: &mut super::journal::Stream) -> error::Result<()> {
        debug_assert!(!self.busy(), "opération de fichier en vol à l'arrêt");
        // Sous `maxmemory`, le segment est en `O_DIRECT` : ces écritures ne sont pas alignées.
        crate::direct::disable(&self.file)?;
        stream.end_turn();
        self.write_rest_sync()?;
        if let Some(boundary) = self.rotation.as_ref().map(|r| r.boundary) {
            stream.take_closed(&mut self.writing, usize::MAX, boundary - self.written);
            self.write_rest_sync()?;
            self.sync_now()?;
            self.rotation.as_mut().unwrap().synced = true;
            // Pas de délai d'erreur à l'arrêt : la rotation part tout de suite,
            // puis la publication d'une base déjà écrite, s'il y en a une.
            self.retry_at = None;
            let now = radixox_lib::sys::Instant::now();
            while let Some(mut t) = self.next_fs(now) {
                t.run_blocking();
                self.fs_done(t, now);
            }
            if self.rotation.is_some() {
                return Err(Error::msg(self.write_err.clone().unwrap_or_default()));
            }
        }
        stream.take_closed(&mut self.writing, usize::MAX, u64::MAX);
        self.write_rest_sync()?;
        self.sync_now()
    }

    /// Écrit le reste de `writing` par des appels bloquants. En échec, ce qui n'est pas
    /// écrit y reste, à sa place dans le flux : l'oublier laisserait un trou dans la
    /// séquence des blocs, et un journal que la reprise refuse.
    fn write_rest_sync(&mut self) -> error::Result<()> {
        while self.done < self.writing.len() {
            let e = match rustix::io::pwrite(&self.file, &self.writing[self.done..], self.file_end) {
                Ok(n) if n > 0 => {
                    self.done += n;
                    self.file_end += n as u64;
                    self.written += n as u64;
                    continue;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Ok(_) => rustix::io::Errno::IO,
                Err(e) => e,
            };
            self.fail_write(Error::from(e).to_string(), radixox_lib::sys::Instant::now());
            return Err(e.into());
        }
        self.writing.clear();
        self.done = 0;
        Ok(())
    }

    /// fsync bloquant de tout ce qui est écrit. Un échec compte comme celui d'un fsync
    /// du service ([`sync_done`](Self::sync_done)) : jamais réessayé.
    fn sync_now(&mut self) -> error::Result<()> {
        self.syncing = Some(self.written);
        let res = rustix::fs::fdatasync(&self.file);
        self.sync_done(res.map_or_else(|e| -e.raw_os_error(), |()| 0));
        Ok(res?)
    }
}

'''+s[b:]
# tests
s=s.replace('''    #[test]
    fn names_and_replid() {''','''    /// Arrêt sous `maxmemory` : le segment est en `O_DIRECT`, les écritures finales n'y sont
    /// pas alignées (EINVAL sur XFS : tout le reste du flux était perdu).
    #[test]
    fn final_flush_leaves_direct_mode() {
        let d = std::env::temp_dir().join(format!("radixox-aof-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut art = OxidArt::new();
        let res = create(&mut art, d.to_str().unwrap()).unwrap();
        let mut w = AofWriter::open(d.to_str().unwrap(), &res, Fsync::EverySec).unwrap();
        let fl = rustix::fs::fcntl_getfl(&w.file).unwrap();
        rustix::fs::fcntl_setfl(&w.file, fl | OFlags::DIRECT).unwrap();
        let mut st = super::super::journal::Stream::new(res.cursor);
        st.push(1, b"*1\\r\\n$4\\r\\nPING\\r\\n");
        w.flush_sync(&mut st).unwrap();
        assert!(!rustix::fs::fcntl_getfl(&w.file).unwrap().contains(OFlags::DIRECT));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `SHUTDOWN` refusé faute de place : le serveur continue, les blocs pas écrits le
    /// seront à leur place (ils étaient oubliés : trou dans la séquence, reprise refusée).
    #[test]
    fn failed_final_flush_keeps_the_blocks() {
        let d = std::env::temp_dir().join(format!("radixox-aof-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.to_str().unwrap();
        let mut art = OxidArt::new();
        let res = create(&mut art, dir).unwrap();
        let mut w = AofWriter::open(dir, &res, Fsync::EverySec).unwrap();
        let mut st = super::super::journal::Stream::new(res.cursor);
        st.push(1, b"*3\\r\\n$3\\r\\nSET\\r\\n$1\\r\\na\\r\\n$1\\r\\n1\\r\\n");
        let full = fs::open("/dev/full", OFlags::RDWR, Mode::empty()).unwrap();
        let seg = core::mem::replace(&mut w.file, full);
        assert!(w.flush_sync(&mut st).is_err());
        w.file = seg;
        st.push(1, b"*3\\r\\n$3\\r\\nSET\\r\\n$1\\r\\nb\\r\\n$1\\r\\n2\\r\\n");
        w.flush_sync(&mut st).unwrap();
        let mut back = OxidArt::new();
        let r = recover(&mut back, dir, true).unwrap().unwrap();
        assert_eq!(r.cursor.seq, 2);
        assert!(back.get(b"a").is_some() && back.get(b"b").is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_and_replid() {''')
open(p,'w').write(s)
p='radixox/src/direct.rs'; s=open(p).read()
s=s.replace('''/// Tampon aligné sur [`BLOCK`], à zéro.''','''/// Retire `O_DIRECT` de `fd` (posé par [`Direct::prepare`]) : écritures non alignées à
/// venir. Plus rien ne doit être en vol sur ce fichier.
pub fn disable(fd: impl rustix::fd::AsFd) -> rustix::io::Result<()> {
    let fl = rustix::fs::fcntl_getfl(&fd)?;
    if fl.contains(OFlags::DIRECT) {
        rustix::fs::fcntl_setfl(&fd, fl - OFlags::DIRECT)?;
    }
    Ok(())
}

/// Tampon aligné sur [`BLOCK`], à zéro.''')
open(p,'w').write(s)
p='radixox/src/uring/core.rs'; s=open(p).read()
s=s.replace('''    /// Des suites de la file `Aof` sont en cours''','''    /// Une écriture ou un fsync du segment de l'AOF est en vol : l'arrêt les attend aussi.
    pub fn aof_op_in_flight(&self) -> bool {
        self.aof.as_ref().is_some_and(|w| w.op_in_flight())
    }

    /// Des suites de la file `Aof` sont en cours''',1)
open(p,'w').write(s)
p='radixox/src/server.rs'; s=open(p).read()
s=s.replace('''    /// Arrêt : les suites de fichiers en cours (rotation de l'AOF, renommage
    /// d'un dump) vont à leur terme avant l'écriture finale du journal.''','''    /// Arrêt : les suites de fichiers en cours (rotation de l'AOF, renommage
    /// d'un dump), l'écriture et le fsync du journal en vol vont à leur terme
    /// avant l'écriture finale du journal.''').replace("if !self.core.fs_pending() {","if !self.core.fs_pending() && !self.core.aof_op_in_flight() {")
open(p,'w').write(s)
