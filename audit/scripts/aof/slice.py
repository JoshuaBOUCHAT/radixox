# slice.py <fichier complet> <dépôt> noms de tests à garder
import sys,re
full=open(sys.argv[1]).read(); keep=sys.argv[3:]
parts=re.split(r'(?=^(?:/// .*\n)+#\[test\]\n)',full,flags=re.M)
out=[]
for x in parts:
    m=re.search(r'#\[test\]\nfn (\w+)',x)
    if not m: out.append(x); continue
    if m.group(1) in keep: out.append(x)
    else:
        # garder ce qui suit la fonction (section, aides)
        end=x.index('\n}\n',m.end())+3; out.append(x[end:].lstrip('\n'))
open(sys.argv[2],'w').write(re.sub(r'\n{3,}','\n\n',''.join(out)))
