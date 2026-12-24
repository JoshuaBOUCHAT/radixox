#!/bin/bash
# matrix.sh <préfixe> <fichier de lignes APP> : une VM à la fois
i=0; while read -r l; do i=$((i+1)); APP="$l" ./vm.sh lw $1.$i.log </dev/null; echo "[$l]"; grep -aE 'RESULTAT|MAUVAIS|Error|ECHEC|entrées' $1.$i.log | cut -c1-600; done < $2
