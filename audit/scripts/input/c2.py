import sys
def sub(s,a,b,n=1):
    assert s.count(a)>=1,a[:80]; return s.replace(a,b,n)
p='radixox/src/exec/aof.rs'; s=open(p).read()
s=sub(s,"    fsync_err: Option<String>,","""    /// fsync en échec, et l'offset écrit à ce moment : ce que le noyau a pu perdre est
    /// avant. Seule une base coupée à cet offset ou après l'efface.
    fsync_err: Option<(String, u64)>,""")
s=sub(s,"    /// Suite de fichiers en vol (§8.6).\n","""    /// Segment courant créé après un fsync en échec sur le précédent : le manifeste ne le
    /// cite pas avant la publication de la base (le précédent, abîmé, serait suivi d'un
    /// autre : reprise refusée).
    uncited: Option<String>,
    /// Suite de fichiers en vol (§8.6).
""")
s=sub(s,"            pending_base: None,\n","            pending_base: None,\n            uncited: None,\n")
s=sub(s,"""    /// Segment suivant créé, manifeste qui le cite ; `seg` : son fichier.
    Rotate { manifest: Manifest, seg: usize },""","""    /// Segment suivant `name` créé, manifeste qui le cite (`None` : pas cité, voir
    /// [`AofWriter::uncited`]) ; `seg` : son fichier.
    Rotate { name: String, manifest: Option<Manifest>, seg: usize },""")
s=sub(s,"""            let mut manifest = self.manifest.clone();
            manifest.incrs.push(name);
            let FdRef::Opened(seg) = seg else { unreachable!() };
            FsWork::Rotate { manifest, seg }""","""            let manifest = self.fsync_err.is_none().then(|| {
                let mut m = self.manifest.clone();
                m.incrs.push(name.clone());
                m
            });
            let FdRef::Opened(seg) = seg else { unreachable!() };
            FsWork::Rotate { name, manifest, seg }""")
s=sub(s,"incrs: self.manifest.incrs.iter().filter(|n| file_index(n).is_some_and(|i| i >= from)).cloned().collect(),","incrs: self.manifest.incrs.iter().chain(&self.uncited).filter(|n| file_index(n).is_some_and(|i| i >= from)).cloned().collect(),")
s=sub(s,"""            FsWork::Rotate { manifest, .. } | FsWork::Publish { manifest, .. } | FsWork::Follow { manifest } => manifest,
        };
        self.tmp_seq += 1;
        let tmp = format!("{MANIFEST}.{}.{}.tmp", self.generation, self.tmp_seq);
        t.replace_file(&self.dir, &tmp, MANIFEST, manifest.render().into_bytes());""","""            FsWork::Rotate { manifest, .. } => manifest.as_ref(),
            FsWork::Publish { manifest, .. } | FsWork::Follow { manifest } => Some(manifest),
        };
        if let Some(manifest) = manifest {
            self.tmp_seq += 1;
            let tmp = format!("{MANIFEST}.{}.{}.tmp", self.generation, self.tmp_seq);
            t.replace_file(&self.dir, &tmp, MANIFEST, manifest.render().into_bytes());
        } else {
            t.sync_dir(&self.dir);
        }""")
s=sub(s,"""            FsWork::Rotate { manifest, seg } => {""","""            FsWork::Rotate { name, manifest, seg } => {""")
s=sub(s,"""                    let name = manifest.incrs.last().cloned().unwrap_or_default();\n""","")
s=sub(s,"""                self.manifest = manifest;
                let rot = self""","""                match manifest {
                    Some(m) => self.manifest = m,
                    None => self.uncited = Some(name),
                }
                let rot = self""")
s=sub(s,"""                // Tout ce qui précède la base est dans un fichier neuf, fsyncé : un
                // fsync raté plus tôt ne compte plus que pour les blocs d'après.
                if self.fsync_err.take().is_some() {
                    rx_eprintln!("[aof] nouvelle base publiée : écritures de nouveau acceptées");
                }
""","""                self.uncited = None;
                // Tout ce qui précède la base est dans un fichier neuf, fsyncé : un
                // fsync raté ne compte plus, sauf s'il couvrait des blocs d'après.
                self.durable = self.durable.max(pos.offset);
                if self.fsync_err.take_if(|(_, upto)| *upto <= pos.offset).is_some() {
                    rx_eprintln!("[aof] nouvelle base publiée : écritures de nouveau acceptées");
                }
""")
s=sub(s,"""        if let Some(rot) = &mut self.rotation
            && !rot.sync_sent
            && self.written == rot.boundary
            && !self.in_flight
            && self.syncing.is_none()
        {
""","""        if let Some(rot) = &mut self.rotation
            && !rot.sync_sent
            && !rot.synced
            && self.written == rot.boundary
            && !self.in_flight
            && self.syncing.is_none()
        {
            if self.fsync_err.is_some() {
                // Un fsync en échec ne se réessaie pas : le suivant réussirait sans que les
                // données soient sur le disque. Le segment suivant est créé sans être cité.
                rot.synced = true;
                return None;
            }
""")
s=sub(s,'self.fsync_err = Some(format!("fsync : {e}"));','self.fsync_err = Some((format!("fsync : {e}"), self.written));')
s=sub(s,"                // La rotation réessaiera son fsync au prochain tour.\n","                // La rotation continue sans fsync (`next_op`).\n")
s=sub(s,"self.write_err.as_deref().or(self.fsync_err.as_deref())","self.write_err.as_deref().or(self.fsync_err.as_ref().map(|(e, _)| e.as_str()))")
# arrêt
s=sub(s,"""            self.sync_now()?;
            self.rotation.as_mut()""","""            if self.fsync_err.is_none() {
                self.sync_now()?;
            }
            self.rotation.as_mut()""")
s=sub(s,"""        self.write_rest_sync()?;
        self.sync_now()
    }""","""        self.write_rest_sync()?;
        if let Some((e, _)) = &self.fsync_err {
            return Err(Error::msg(e.clone()));
        }
        self.sync_now()
    }""")
open(p,'w').write(s)
p='radixox/src/uring/tests.rs'; s=open(p).read()
s=sub(s,"    /// Une écriture liée vient d'être retenue : son fsync la suit.","    /// Le prochain fsync de l'AOF échoue (EIO), une fois : comme le noyau, le suivant réussit.\n    sync_fails: bool,\n    /// Une écriture liée vient d'être retenue : son fsync la suit.")
s=sub(s,"            link_held: false,\n","            sync_fails: false,\n            link_held: false,\n")
s=sub(s,"                Op::JournalSync { fd, writer } => {\n","                Op::JournalSync { writer, .. } if std::mem::take(&mut self.sync_fails) => {\n                    self.completions.push(Completion::JournalSync { res: -rustix::io::Errno::IO.raw_os_error(), writer });\n                }\n                Op::JournalSync { fd, writer } => {\n")
s=sub(s,"// ── appendfsync always : commit groupé","""/// Avance d'une seconde : le fsync `everysec` part.
fn one_second(f: &mut Fake) {
    f.clock += Duration::from_secs(1);
    f.core.set_now(f.clock);
    f.core.fire_timers();
    f.settle();
}

/// Un fsync en échec ne se réessaie pas, même par la rotation : le segment abîmé reste le
/// dernier cité jusqu'à la nouvelle base. Une coupure avant la publication redémarre sur
/// ce qui était durable (avant : « bloc invalide au milieu du journal », refus).
#[test]
fn rewrite_after_a_failed_fsync_never_buries_the_damaged_segment() {
    let dir = test_dir("aof-eio-rotate");
    let mut f = fake_with_aof(&dir, Config { max_conn: 8, reserved: 0, ..Config::default() });
    f.wall = Some(1_000);
    let c = f.connect();
    f.send(c, b"SET a 1\\r\\n");
    f.settle();
    one_second(&mut f);
    let good = f.core.aof().unwrap().durable;
    f.sync_fails = true;
    f.send(c, b"SET b 2\\r\\n");
    f.settle();
    one_second(&mut f);
    assert!(f.core.aof().unwrap().error().is_some());
    f.take(c);
    // La base ne finit pas : ses fichiers attendent, seule la rotation avance.
    f.send(c, b"BGREWRITEAOF\\r\\n");
    while !dir.join("journal.2.rxj").exists() || f.core.fs_pending() {
        f.step();
        if manifest_of(&dir).base != "base.1.rxdb" {
            break;
        }
        // Coupure ici : le bloc du fsync raté n'a pas atteint le disque.
        let cut = test_dir("aof-eio-rotate-cut");
        std::fs::create_dir_all(&cut).unwrap();
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), cut.join(e.file_name())).unwrap();
        }
        let seg = std::fs::OpenOptions::new().write(true).open(cut.join("journal.1.rxj")).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&seg, &[0xAA; 8], good + 44).unwrap();
        let (got, _) = recover_state(&cut, 1_000, true).unwrap();
        assert_eq!(got, ["a str 1 KeyWithoutTtl"]);
        let _ = std::fs::remove_dir_all(&cut);
    }
    while f.core.bgsave_running() || f.core.aof().unwrap().rewriting() || f.core.fs_pending() {
        f.step();
    }
    // Publiée : base neuve, segment suivant cité, écritures de nouveau acceptées.
    f.take(c);
    f.send(c, b"SET d 4\\r\\n");
    f.settle();
    assert_eq!(f.take(c), "+OK\\r\\n");
    let m = manifest_of(&dir);
    assert_eq!((m.base.as_str(), m.incrs.as_slice()), ("base.2.rxdb", &["journal.2.rxj".to_string()][..]));
    let (got, _) = recover_state(&dir, 1_000, false).unwrap();
    assert_eq!(got, state(&mut f.core.art));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Le fsync en échec couvrait le segment d'après la coupure : la base publiée ne contient
/// pas ces blocs, elle n'efface pas l'erreur (avant : écritures acceptées à la suite d'un
/// trou, perdues à la coupure).
#[test]
fn a_base_only_clears_fsync_errors_it_covers() {
    let dir = test_dir("aof-eio-next");
    let mut f = fake_with_aof(&dir, Config { max_conn: 8, reserved: 0, ..Config::default() });
    f.wall = Some(1_000);
    let c = f.connect();
    f.send(c, b"SET a 1\\r\\n");
    f.settle();
    let (_, main_syncs) = (f.fs_stalled = false, f.core.aof().unwrap().durable);
    f.send(c, b"BGREWRITEAOF\\r\\nSET b 2\\r\\n");
    // Rotation finie, base pas encore publiée : son renommage est retenu.
    while !manifest_of(&dir).incrs.contains(&"journal.2.rxj".to_string()) || f.core.aof_pending() > 0 {
        f.step();
    }
    assert_eq!(manifest_of(&dir).base, "base.1.rxdb", "base publiée trop tôt");
    f.fs_stalled = true;
    f.settle();
    f.sync_fails = true;
    one_second(&mut f);
    assert!(f.core.aof().unwrap().error().is_some(), "durable au départ : {main_syncs}");
    f.fs_stalled = false;
    while f.core.bgsave_running() || f.core.aof().unwrap().rewriting() || f.core.fs_pending() {
        f.step();
    }
    assert_eq!(manifest_of(&dir).base, "base.2.rxdb");
    f.take(c);
    f.send(c, b"SET d 4\\r\\n");
    f.settle();
    assert!(f.take(c).starts_with("-MISCONF"), "écriture acceptée après un trou");
    // Une réécriture de plus couvre tout.
    f.send(c, b"BGREWRITEAOF\\r\\n");
    f.settle();
    while f.core.bgsave_running() || f.core.aof().unwrap().rewriting() || f.core.fs_pending() {
        f.step();
    }
    f.take(c);
    f.send(c, b"SET d 4\\r\\n");
    f.settle();
    assert_eq!(f.take(c), "+OK\\r\\n");
    let (got, _) = recover_state(&dir, 1_000, false).unwrap();
    assert_eq!(got, state(&mut f.core.art));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── appendfsync always : commit groupé""")
s=s.replace("    let (_, main_syncs) = (f.fs_stalled = false, f.core.aof().unwrap().durable);\n","").replace(', "durable au départ : {main_syncs}"','').replace(" || f.core.aof_files_pending()","")
open(p,'w').write(s)
