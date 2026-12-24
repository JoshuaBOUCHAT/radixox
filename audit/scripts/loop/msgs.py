[('cancel',"""Boucle : une annulation de recv qui arrive après la reprise ne laisse plus la connexion sourde

Budget d'entrée : `throttle` annule le recv, `resume` pouvait passer avant le CQE `ECANCELED`.
`recv_armed` encore vrai, rien n'était réarmé, et le CQE ne faisait rien : connexion ouverte
mais plus jamais lue. Le CQE réarme maintenant, sauf connexion encore suspendue."""),
('park',"""Boucle : une connexion suspendue qui se parque reste reconnue à la reprise

`park` renouvelait l'époque ; `throttled` gardait l'ancienne, la connexion n'était plus jamais
relancée. L'époque reste celle de l'accept (au plus un job par connexion)."""),
('drained',"""Boucle : pas d'interblocage du budget d'entrée derrière un client bloqué

Une connexion suspendue pendant qu'elle était parquée, puis vidée, n'était pas relancée tant
que le total restait haut. Si le budget était tenu par des commandes derrière un BLPOP, le
LPUSH qui l'aurait débloqué n'était jamais lu."""),
('slot',"""maxmemory : les accepts en attente de place comptent dans les slots (panic « slot libre »)

Jusqu'à 16 connexions pouvaient attendre leur place sans réserver de slot : avec peu de slots
libres, leur installation paniquait et arrêtait le serveur."""),
('timers',"""Clients bloqués : les échéances d'attentes finies sont retirées du tas

Chaque BLPOP servi laissait son minuteur jusqu'à l'échéance : avec un délai d'une heure, un
worker actif gardait une entrée par tâche. Purge amortie quand les mortes dépassent les vivantes."""),
('subs',"""Pub/Sub : un client coupé dans la fenêtre n'est plus inscrit par la frame suivante

`GET gros` puis `SUBSCRIBE` dans la même fenêtre : coupé par sa limite de sortie, le client
était inscrit quand même. L'entrée survivait au slot, dont le client suivant ne pouvait plus
s'abonner à ce canal."""),
('idle',"""RADIXOX_TIMEOUT épargne les clients qui attendent le serveur

Comme Redis : abonnés, bloqués, en WAIT, parqués, suspendus et liens de réplication ne sont
plus fermés pour inactivité ; la fin d'un envoi compte comme activité."""),
('transient',"""Boucle : un échec passager d'io_uring_enter n'arrête plus le serveur

EAGAIN (mémoire du noyau), EBUSY ou EINTR à la soumission sortaient de la boucle : tous les
clients coupés, sans save d'arrêt. Les SQE restent en file, l'appel suivant les reprend."""),
('close',"""Boucle : un close en file ne ferme plus la connexion neuve qui reprend le slot

`close` passe par la SQ, la pose d'un fichier dans un slot est immédiate (`register`). Un RST et
un accept dans la même récolte : le close fermait la nouvelle connexion. Les close en file sont
soumis avant la pose."""),
('env',"""Binaire sans libc : environnement lu sur la pile initiale

`/proc/self/environ` est illisible sans /proc ou quand le processus n'est pas « dumpable »
(setcap, binaire sans droit de lecture) : toute la configuration, mot de passe et port compris,
était ignorée en silence."""),
('dump',"""Les réservations virtuelles restent hors des core dumps

Un crash poussait ~390 Gio de zéros dans systemd-coredump : processus vivant plus de 100 s, port
pris, clients figés. MADV_DONTDUMP sur les plages d'au moins 256 Mio : port rendu en 0,8 s.
En contrepartie les données (nœuds, valeurs) ne sont plus dans le core ; piles et registres si."""),
('fuzz',"""Fuzz du cœur contre un noyau hostile

Complétions en retard et réordonnées, envois courts ou en erreur, recv arrêtés, FIN, RST,
clients qui ne lisent plus, petits budgets ; oracle par client, conservation des éléments de
liste, contiguïté Pub/Sub, vivacité et restitution finales. `check_invariants` admet une lecture
en flux en attente de sortie et un job de connexion déjà coupée.""")]
