# ci.sh message fichiers... ; ligne d'attribution ajoutée
m="$1"; shift; git add "$@" && git commit -q -m "$m

Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>" && git log --oneline -1
