# Décisions — notifyd

Décisions produit et techniques prises par rmzlb, avec leur raison. Le code fait foi pour le comportement ; ce fichier dit pourquoi, et ce qu'il ne faut pas « corriger ». Une décision remplacée est réécrite ou retirée : l'historique reste dans git. Toute nouvelle décision s'ajoute ici dans le même changement que le code.

## Envoi

- **2026-10-31 — notifyd seul envoie** : SqareX et HelmAI passent par notifyd pour tout e-mail et SMS, jamais un SDK fournisseur ; l'entrant (réception Resend, vérification de webhook) n'est pas de l'envoi. Contrat tenu par notifyd : 20 Mo de pièces par e-mail (décision du 2027-01-02), pas de `content_id` (une image inline est un fichier joint). Pourquoi : un seul endroit pour le choix du fournisseur, la suppression, le suivi et le basculement (détail : hai-be docs/decisions/communication.md).
- **2027-01-02 — 20 Mo de pièces par e-mail** (rmzlb : « 20 ») : `/v1/send` et `/v1/schedule` lisent jusqu'à 30 MiB (20 Mo en base64 plus le texte), seulement pour une clé connue et vérifiée avant lecture (`src/api/body_limit.rs`) ; toute autre requête reste à 5 MiB. Pourquoi : SqareX acceptait déjà 20 Mo et notifyd les refusait après coup.
- **2027-01-02 — Le secours e-mail n'a jamais le dernier mot** : secours proposé à rmzlb pour SqareX et HelmAI : Cloudflare, pas AWS SES (Resend envoie déjà par SES, une panne d'Amazon toucherait les deux) ; pas encore activé. Cloudflare prend moins que Resend (25 MiB par message, une seule adresse de réponse, quota d'un compte neuf) : son refus remet l'envoi en attente au lieu de le clore, et ce qu'il ne peut pas porter attend Resend (`src/failover.rs`).
- **2026-10-31 — Événements Cloudflare** : consommateur pull de queue (`CLOUDFLARE_EMAIL_EVENTS_QUEUE_ID` + `CLOUDFLARE_QUEUES_API_TOKEN`), inactif tant que non définis ; la queue demande 20 retries + DLQ. Pourquoi : mêmes effets que le webhook Resend (rebonds, plaintes) pour les instances qui envoient par Cloudflare. ⚠ à vérifier : correspondance message_id d'envoi = messageId d'événement jamais confirmée.
- **2026-08-12 — Webhooks Resend ingérés** (`POST /webhooks/resend`, svix, fail-closed 503 sans `RESEND_WEBHOOK_SECRET`) : rebond permanent ou plainte ⇒ `email_suppressions` (unique partiel par projet + adresse active) ; le worker fait échouer tout envoi vers une adresse supprimée AVANT l'appel fournisseur (terminal, sans retry) ; lever une suppression = audité, jamais effacé ; compte Resend partagé → filtrer par le tag `notifyd_job_id`, ignorer les `delivered` non tagués.
- **2026-08-12 — Idempotence « Stripe-like »** (migration 014) : clé tenue par un job vivant ou réussi → le POST rend le même job intouché ; `failed`/`cancelled` libèrent la clé (index unique partiel `jobs_active_idempotency_key`) ; course résiduelle → 409, l'appelant rejoue. Pourquoi : la contrainte totale bloquait tout renvoi et le `DO UPDATE` renvoyait un e-mail déjà `sent`.
- **2026-07-09 / 09-29 — `from` par projet** (migration 007, repli = `from` global de l'instance) ; `from_name` par message (e-mail seulement, 1–100 caractères, sans `" < > \`, sinon 422 ; une variable de template ne devient jamais l'expéditeur) ; `from_local_part` par message sur le domaine du projet.

## Données

- **2026-12-17 — Expurgation des payloads** : `jobs.payload` ne garde que cc / reply_to / tags + `redacted_at` / `content_bytes` dès l'envoi (même UPDATE) ; `failed` / `cancelled` gardent le contenu 7 jours puis le balayage horaire expurge et le retry manuel est refusé ; migration `026_redact_job_payload.sql` rejoue au boot (`src/redaction.rs`). Pourquoi : aucun contenu patient durable chez le transporteur.

## SMS

- **2026-10-17 — Bascule Twilio → smsmode planifiée, prod toujours Twilio** (vérifié 2026-11-02) : commutateur `SMS_PROVIDER`, transactionnel seulement (pas de STOP), un numéro pour envoi et réception, RCS plus tard ; webhooks signés HMAC-SHA256 (`X-Smsmode-256: sha256=<hex>`), retries 30 s → 24 h ; les MO se lisent dans les deux encodages (GSM7 et UNICODE) ; UNICODE = 70 caractères/segment et ê ç ’ « » ne sont pas GSM7 ; une réponse n'arrive jamais sur un expéditeur alphanumérique. Bloquants : travail entrant HelmAI (réponses) et crédit / offre tarifaire du compte.

- **2026-12-28 — Un SMS refusé par smsmode après acceptation repart une fois par le secours** (go de rmzlb) : smsmode bloque tout lien dont le domaine n'est pas en liste blanche et ne le dit que dans son rapport (`SPAM`, environ 0,1 s après le `201`). `SPAM` n'est donc plus un refus définitif ; `INVALID_PHONE_NUMBER`, `BLACKLISTED` et `UNDELIVERED` le restent. Remplace la règle du 2026-12-22 « `SPAM` ne repart jamais ailleurs ». Conséquence sur l'expurgation du 2026-12-17 : avec un secours configuré, le texte d'un SMS accepté par smsmode reste jusqu'à son rapport, sinon jusqu'au balayage horaire passé dix minutes (`src/sms_relay.rs`, migration `027_sms_relay.sql`).

## Exploitation

- **2026-08-12 — Pas de rotation des secrets exposés dans une sortie de commande** (option notée 2/10, choisie en connaissance de cause) ; la rotation de `NOTIFYD_API_KEY` est mise de côté. Re-poser la question seulement si le stack est compromis ou les logs partagés.
