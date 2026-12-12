#!/usr/bin/env python3
"""Lignes de code Rust du dépôt : code réel contre tests, par crate.

    scripts/loc.py            # tableau par crate
    scripts/loc.py --files    # détail par fichier

Une ligne compte si elle porte du code hors commentaire (lignes vides, `//`, `///`,
`/* */` ignorés ; une chaîne multiligne compte). Rangement :
- test : `tests/`, blocs `#[cfg(test)]` (mod, fn, impl… jusqu'à la fin de l'item),
  fichiers déclarés par `#[cfg(test)] mod x;`, et `oxidart-legacy` (oracle des tests
  différentiels, non publié) ;
- outils : `examples/`, `benches/`, crates sous `scripts/` ;
- code : le reste.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CFG_TEST = re.compile(r"#\[cfg\((test|all\([^\]]*\btest\b[^\]]*)\)\]")


def code_lines(src):
    """Par ligne : texte hors commentaires, chaînes vidées (les accolades d'une chaîne ou
    d'un caractère ne comptent pas)."""
    out, cur = [], []
    i, n, depth = 0, len(src), 0  # depth : commentaires /* */ imbriqués
    in_str, raw_hashes = False, -1
    while i < n:
        c = src[i]
        if c == "\n":
            out.append("".join(cur))
            cur = []
            i += 1
            continue
        if depth:
            if src.startswith("/*", i):
                depth += 1
                i += 2
            elif src.startswith("*/", i):
                depth -= 1
                i += 2
            else:
                i += 1
            continue
        if in_str:
            cur.append("s")  # le contenu d'une chaîne est du code
            if raw_hashes >= 0:
                end = '"' + "#" * raw_hashes
                if src.startswith(end, i):
                    in_str = False
                    i += len(end)
                    continue
            elif c == "\\":
                i += 2
                continue
            elif c == '"':
                in_str = False
            i += 1
            continue
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j < 0 else j
            continue
        if src.startswith("/*", i):
            depth = 1
            i += 2
            continue
        m = re.match(r'b?r(#*)"', src[i:i + 40])
        if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            in_str, raw_hashes = True, len(m.group(1))
            cur.append('"')
            i += m.end()
            continue
        if c == '"':
            in_str, raw_hashes = True, -1
            cur.append('"')
            i += 1
            continue
        if c == "'":
            # caractère ('a', '\n', '\u{..}', '{') ou durée de vie ('a sans fermeture)
            m = re.match(r"'(\\u\{[0-9a-fA-F]+\}|\\.|[^\\'])'", src[i:i + 12])
            if m:
                cur.append("'c'")
                i += m.end()
                continue
        cur.append(c)
        i += 1
    out.append("".join(cur))
    return out


def split_file(path, test_whole):
    """(code, test) lignes d'un fichier."""
    lines = code_lines(path.read_text())
    if test_whole:
        return 0, sum(1 for l in lines if l.strip())
    code = test = 0
    i = 0
    while i < len(lines):
        l = lines[i]
        if not l.strip():
            i += 1
            continue
        if CFG_TEST.search(l) and "not(" not in l:
            # l'item qui suit l'attribut : jusqu'au `;` ou à l'accolade refermée
            bal, opened, j = 0, False, i
            while j < len(lines):
                t = lines[j]
                if t.strip():
                    test += 1
                body = CFG_TEST.sub("", t) if j == i else t
                for ch in body:
                    if ch == "{":
                        bal += 1
                        opened = True
                    elif ch == "}":
                        bal -= 1
                j += 1
                if opened and bal <= 0:
                    break
                if not opened and body.rstrip().endswith(";"):
                    break
            i = j
            continue
        code += 1
        i += 1
    return code, test


def test_submodules(files):
    """Fichiers déclarés par `#[cfg(test)] mod x;`."""
    out = set()
    for f in files:
        src = code_lines(f.read_text())
        base = f.parent if f.name in ("lib.rs", "main.rs", "mod.rs") else f.parent / f.stem
        for a, b in zip(src, src[1:] + [""]):
            if CFG_TEST.search(a) and "not(" not in a:
                m = re.match(r"\s*(pub(\([^)]*\))?\s+)?mod\s+(\w+)\s*;", CFG_TEST.sub("", a) or b) or \
                    re.match(r"\s*(pub(\([^)]*\))?\s+)?mod\s+(\w+)\s*;", b)
                if m:
                    for c in (base / f"{m.group(3)}.rs", base / m.group(3) / "mod.rs"):
                        if c.exists():
                            out.add(c.resolve())
    return out


def crate_of(rel):
    p = rel.parts
    return "/".join(p[:2]) if p[0] == "scripts" else p[0]


def main():
    files = sorted(
        f for f in ROOT.rglob("*.rs")
        if "target" not in f.relative_to(ROOT).parts and not f.relative_to(ROOT).parts[0].startswith(".")
    )
    test_files = test_submodules(files)
    rows = {}
    detail = []
    for f in files:
        rel = f.relative_to(ROOT)
        crate = crate_of(rel)
        tool = rel.parts[0] == "scripts" or "examples" in rel.parts or "benches" in rel.parts
        whole = (not tool) and ("tests" in rel.parts or crate == "oxidart-legacy" or f.resolve() in test_files)
        c, t = split_file(f, whole)
        r = rows.setdefault(crate, [0, 0, 0])
        if tool:
            r[2] += c + t
        else:
            r[0] += c
            r[1] += t
        detail.append((str(rel), c, t, tool))

    if "--files" in sys.argv:
        print(f"{'fichier':<50} {'code':>7} {'test':>7}")
        for name, c, t, tool in detail:
            print(f"{name:<50} {0 if tool else c:>7} {t if not tool else 0:>7}" + ("  (outils)" if tool else ""))
        print()

    w = max(len(k) for k in rows) + 2
    print(f"{'crate':<{w}} {'code':>8} {'tests':>8} {'outils':>8} {'tests/code':>11}")
    print("─" * (w + 38))
    tot = [0, 0, 0]
    for k, (c, t, o) in sorted(rows.items(), key=lambda kv: -kv[1][0]):
        ratio = f"{t / c:.2f}" if c else "—"
        note = "  (oracle des tests)" if k == "oxidart-legacy" else ""
        print(f"{k:<{w}} {c:>8} {t:>8} {o:>8} {ratio:>11}{note}")
        tot = [a + b for a, b in zip(tot, (c, t, o))]
    print("─" * (w + 38))
    print(f"{'total':<{w}} {tot[0]:>8} {tot[1]:>8} {tot[2]:>8} {tot[1] / tot[0]:>11.2f}")


if __name__ == "__main__":
    main()
