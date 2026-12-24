import re
p='radixox/src/exec/journal.rs'; s=open(p).read()
a="            if let Some(m) = tail {\n                members.push(m);\n"
assert a in s
s=s.replace(a,"            if let Some(m) = tail {\n                #[cfg(test)]\n                std::eprintln!(\"MUTANT {}\", m.len());\n                return;\n")
open(p,'w').write(s)
