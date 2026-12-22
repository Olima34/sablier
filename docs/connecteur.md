# Connecteur lecture seule

Sablier peut exposer une vue filtrée et en lecture seule de ses données, pour
être interrogé par un assistant personnel. Le serveur est éteint par défaut :
sans activation explicite, rien n'écoute et rien ne change au comportement de
l'application.

## Principes

- Écoute sur `127.0.0.1` uniquement (port 47821 par défaut). Rien n'est exposé
  sur le réseau local ni sur Internet. L'accès distant passe par Tailscale
  Serve, qui publie le service en HTTPS privé sur le nom MagicDNS du Mac.
- Lecture seule stricte : seules les requêtes `GET` existent, aucun handler
  n'écrit, ni dans les fichiers ni dans l'état de l'application.
- Clé API obligatoire en en-tête `X-API-Key` sur toutes les routes. Seule son
  empreinte SHA-256 est conservée sur le Mac.
- Listes blanches de champs : `reglages.json` n'est jamais servi (IBAN, BIC,
  SIRET, identités), les factures sont servies sans leurs blocs `prestataire`
  et `client` figés, `notes.json` et les pièces jointes des tâches sont hors
  périmètre.
- Éteint en mode test (`SABLIER_DONNEES`) et en auto-test.

## Endpoints

| Route | Contenu |
|---|---|
| `GET /v1/sante` | État du connecteur et version de l'app |
| `GET /v1/resume` | Impayés et retards, émis et encaissé de l'année, minutes du mois, tâches ouvertes, échéances des 30 prochains jours, chrono en cours |
| `GET /v1/factures` | Factures, filtres `statut` et `annee` |
| `GET /v1/factures/<numero>` | Une facture avec le détail de ses lignes, sans identités |
| `GET /v1/journal?mois=AAAA-MM` | Lignes du mois de facturation et total des minutes |
| `GET /v1/taches` | Tâches ouvertes par défaut, paramètre `statut` |
| `GET /v1/echeances?jours=90` | Échéances administratives à venir |

Le résumé n'agrège que des champs déjà stockés : le moteur de facturation
reste dans `js/calculs.js` et n'est pas dupliqué en Rust.

## Activation

1. Générer une clé et son empreinte :

   ```bash
   CLE=$(openssl rand -hex 32)
   echo "$CLE"   # à conserver dans le coffre de l'assistant, affichée une seule fois
   printf %s "$CLE" | shasum -a 256
   ```

2. Écrire `~/Library/Application Support/Sablier/connecteur.json` (hors du
   dossier `Donnees/` : ni exporté, ni sauvegardé avec les données), en
   permissions `0600` :

   ```json
   { "actif": true, "port": 47821, "cleSha256": "<empreinte hexadécimale>" }
   ```

3. Relancer Sablier, puis vérifier en local :

   ```bash
   curl -H "X-API-Key: $CLE" http://127.0.0.1:47821/v1/resume
   ```

4. Publier en HTTPS privé sur le tailnet (jamais Funnel, qui exposerait le
   service sur Internet) :

   ```bash
   tailscale serve --bg 47821
   curl -H "X-API-Key: $CLE" https://<mac>.<tailnet>.ts.net/v1/resume
   ```

Pour désactiver : passer `"actif"` à `false` ou supprimer le fichier, puis
relancer Sablier. Pour révoquer la clé : en générer une nouvelle et remplacer
l'empreinte.
