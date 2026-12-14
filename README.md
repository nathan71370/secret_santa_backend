# secret_santa_rs

Backend du Secret Santa de `santa.limperiam.com` : inscriptions avec deadline,
tirage automatique, mails de résultat, profils et historique des cadeaux.
Remplace `secret_santa_v2` (Java, fichier `players.txt`).

Design : [`docs/superpowers/specs/2026-09-29-secret-santa-design.md`](docs/superpowers/specs/2026-09-29-secret-santa-design.md)
Frontend : `frontend/secret-santa` (stack Komodo séparée, même domaine).

## Développement local

```bash
APP_ENV=development \
ADMIN_EMAIL=ton@email.fr \
AUTH_DEV_USER='ton@email.fr,Nathan,admin' \
DATABASE_PATH=./data/santa.db UPLOADS_DIR=./data/uploads \
BIND_ADDR=127.0.0.1:8080 APP_URL=http://localhost:5173 MAIL_DELAY_MS=0 \
cargo run
```

`AUTH_DEV_USER` (`email,pseudo[,admin]`) court-circuite la connexion (aucune
variable `OIDC_*` n'est alors nécessaire) ; le serveur refuse de démarrer s'il
est défini sans `APP_ENV=development`. En développement, les mails sont écrits
dans les logs au lieu de partir. `APP_URL` doit valoir l'origine du front
(Vite : `http://localhost:5173`), sinon les écritures sont refusées (contrôle
`Origin`).

Pour essayer la vraie connexion en local, retirer `AUTH_DEV_USER` et donner
`OIDC_ISSUER`, `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET` d'un fournisseur OpenID
Connect qui accepte l'URI de redirection `http://localhost:5173/auth/callback`.
En http sur `localhost`, les cookies perdent le préfixe `__Host-` et l'attribut
`Secure`.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

## Variables d'environnement

| Variable | Obligatoire | Défaut | Rôle |
|---|---|---|---|
| `ADMIN_EMAIL` | **oui** | — | Reçoit le mail d'échec du tirage automatique |
| `SMTP_HOST` | **oui** (hors dev) | — | Serveur SMTP |
| `SMTP_FROM` | **oui** avec `SMTP_HOST` | — | Expéditeur autorisé par le fournisseur |
| `SMTP_PORT` | non | `587` | `465` = TLS implicite, sinon STARTTLS |
| `SMTP_USER` / `SMTP_PASS` | non | — | |
| `APP_URL` | **oui** | — (`https://santa.limperiam.com` dans `compose.yaml`) | Origine publique du site, sans chemin : URI de redirection `<APP_URL>/auth/callback`, contrôle `Origin`, liens des mails, attributs des cookies. `https` obligatoire, sauf `http://localhost` |
| `OIDC_ISSUER` | **oui** (sauf `AUTH_DEV_USER`) | — | Émetteur OpenID Connect, tel que le fournisseur le publie. La découverte (`<émetteur>/.well-known/openid-configuration`) est tentée au démarrage et, si le fournisseur ne répond pas, à la première utilisation : le service démarre quand même |
| `OIDC_CLIENT_ID` | **oui** (sauf `AUTH_DEV_USER`) | — (`santa` dans `compose.yaml`) | Identifiant du client |
| `OIDC_CLIENT_SECRET` | **oui** (sauf `AUTH_DEV_USER`) | — | Secret du client, présenté en `client_secret_basic` |
| `OIDC_SCOPES` | non | `openid profile email groups` | Portées demandées. `email` est indispensable |
| `OIDC_ADMIN_GROUP` | non | `admin` | Groupe (revendication `groups`) dont les membres sont administrateurs |
| `AUTH_URL` | non | `http://limperiam-auth:3000` | SSO, par le réseau Docker : annuaire seulement |
| `AUTH_DIRECTORY_TOKEN` | oui en production | — | Jeton de service présenté au SSO (`Authorization: Bearer`) pour lire l'annuaire, adresses comprises : même valeur que `DIRECTORY_TOKEN` côté `limperiam-auth`, 32 caractères au moins (`openssl rand -hex 32`). Absent : le service démarre, mais la page des comptes et la création d'édition répondent 503 `DIRECTORY_NOT_CONFIGURED`. Inutile avec `AUTH_DEV_USER` |
| `AUTH_PUBLIC_URL` | non | `https://auth.limperiam.com` | Origine publique du SSO : préfixe des photos de profil (`avatarUrl`), chargées directement par le navigateur avec le cookie SSO. Une photo (`picture`) hébergée ailleurs est ignorée |
| `DATABASE_PATH` | non | `/data/santa.db` | |
| `UPLOADS_DIR` | non | `/data/uploads` | Photos des cadeaux |
| `BIND_ADDR` | non | `0.0.0.0:8080` | |
| `MAIL_DELAY_MS` | non | `1000` | Pause entre deux mails d'une vague |
| `APP_ENV` | non | `production` | `development` : mails journalisés, `AUTH_DEV_USER` permis |
| `AUTH_DEV_USER` | non | — | Dev uniquement |
| `RUST_LOG` | non | `info` | |
| `TZ` | non | `Europe/Paris` (compose) | Horodatage des logs seulement : les dates des mails sont toujours affichées à l'heure de Paris |
| `SANTA_HOST` | non | `santa.limperiam.com` | `compose.yaml` uniquement : hôte de la règle Traefik (pas lu par le binaire) |

`AUTH_LOGIN_URL` et `PUBLIC_ORIGIN` n'existent plus (`PUBLIC_ORIGIN` est
remplacé par `APP_URL`).

## Connexion (OpenID Connect)

Le backend est le client OpenID Connect (« relying party ») ; le navigateur ne
voit jamais de jeton. Routes, sur la même origine que le site (Traefik envoie
`/auth/` ici, comme `/api`) :

- `GET /auth/login?next=<chemin local>` : redirige vers le fournisseur (code
  d'autorisation + PKCE S256, `state`, `nonce`). La transaction reste dix
  minutes dans un cookie `HttpOnly` du navigateur.
- `GET /auth/callback` : échange le code, vérifie le jeton d'identité
  (signature, émetteur, audience, expiration, `nonce`), ouvre la session et
  renvoie vers `next` (chemins locaux seulement).
- `POST /auth/logout` (formulaire, même origine) : ferme la session ici, puis
  chez le fournisseur (`end_session_endpoint`) s'il en a un. `GET` : 405.

**Session** : identifiant aléatoire de 256 bits dans le cookie
`__Host-santa_session` (`HttpOnly`, `Secure`, `SameSite=Lax`), dont seul le
SHA-256 est en base (table `sessions`), avec l'identité et les jetons. Elle
dure 30 jours après la connexion. Quand le jeton d'accès a expiré, la requête
suivante le renouvelle avec le jeton de rafraîchissement (une seule fois par
session, même sous requêtes simultanées) et relit l'identité : c'est ainsi
qu'un compte désactivé ou un accès retiré prend effet. Refus du fournisseur
(`invalid_grant`) : session supprimée, 401. Fournisseur injoignable : 503
`IDENTITY_UNAVAILABLE`, session conservée.

**Identité** — ce que le jeton d'identité doit contenir :

| Revendication | Usage |
|---|---|
| `sub` | Numéro du compte (`players.sso_user_id`) : entier positif canonique (`^[1-9][0-9]{0,14}$`), le même que `userId` dans l'annuaire. Autre chose : connexion refusée |
| `email` | Adresse du joueur (obligatoire ; refusée si `email_verified` vaut `false`) |
| `name`, à défaut `preferred_username` | Pseudo |
| `groups` | Administrateur si la liste contient `OIDC_ADMIN_GROUP` |
| `picture` | Photo de profil, si elle est servie par `AUTH_PUBLIC_URL` |

Qui a le droit d'entrer est décidé par le fournisseur : il n'ouvre pas la
connexion à qui l'application n'est pas ouverte.

## Mise en service

1. Déployer `limperiam-auth` avec la route `GET /api/admin/users` et un
   `DIRECTORY_TOKEN` (`openssl rand -hex 32`), puis dans
   `https://auth.limperiam.com/admin` créer l'application `santa`
   (URL `https://santa.limperiam.com`), ouverte aux groupes `potes` et `admin`,
   et son client OpenID Connect : URI de redirection
   `https://santa.limperiam.com/auth/callback`, URI de retour après
   déconnexion `https://santa.limperiam.com/`, authentification
   `client_secret_basic`, portées `openid profile email groups`.
2. Komodo : Stack `secret_santa_backend` sur ce dépôt (`compose.yaml`), avec
   `ADMIN_EMAIL`, `SMTP_HOST`, `SMTP_FROM` (+ `SMTP_USER`/`SMTP_PASS`),
   `AUTH_DIRECTORY_TOKEN` (la valeur du `DIRECTORY_TOKEN` de l'étape 1),
   `OIDC_ISSUER` et `OIDC_CLIENT_SECRET` (le client de l'étape 1).
   Déployer ; vérifier `https://santa.limperiam.com/api/health` → `ok`, puis
   que `https://santa.limperiam.com/auth/login` renvoie vers le fournisseur.
3. Déployer le Stack `secret_santa_frontend`.
4. Dans l'admin du site : importer le `players.txt` de l'an dernier. Si
   quelqu'un a changé d'adresse depuis, l'import crée une seconde fiche :
   « Fusionner des doublons » rattache l'ancienne fiche à la nouvelle.
5. Créer l'édition de l'année (budget, deadline, date de révélation) : l'annonce part à tous.

## Fonctionnement

- **Tirage automatique** : une boucle vérifie chaque minute les éditions dont
  la deadline est passée. L'état est en base : si le conteneur était arrêté à
  la deadline, le tirage part au redémarrage. La transition vers `drawn` est
  conditionnelle : impossible de tirer deux fois.
- **Fusion de doublons** (`POST /api/admin/players/{id}/merge`, `{ "into": … }`) :
  inscriptions, tirages et cadeaux de l'ancienne fiche passent à la nouvelle,
  puis l'ancienne est supprimée, en une transaction. Refusée si l'ancienne
  fiche est reliée à un compte SSO (elle se recréerait à la connexion
  suivante), ou si les deux fiches figurent dans une même édition.
- **Relance** : 48 h avant la deadline, une fois, aux comptes sans réponse.
- **Révélation** : chaque édition porte une date de révélation (`revealAt`,
  choisie à la création, modifiable même après le tirage).
- **Cadeau acheté** (`PUT /api/editions/current/gift-bought`, `{ "bought": … }`) :
  chaque donneur confirme son achat ; la page des participants le montre.
  15 jours avant la révélation, un mail part une fois aux donneurs qui n'ont
  pas confirmé. Rien ne part si la date est fixée à moins de 15 jours.
- **Participants** (`GET /api/players`) : ceux de la dernière édition
  seulement, pas tous ceux qui ont joué un jour.
- **Échec** (moins de 3 inscrits, contrainte de l'an dernier insoluble) :
  l'édition passe en `failed`, l'admin reçoit un mail ; repousser la deadline
  la rouvre.
- **Mails** : un par seconde, en tâche de fond. Un arrêt en pleine vague laisse
  des envois `pending`, renvoyés au démarrage suivant.
- **Secret** : aucune route ne révèle les paires, admin compris ; chacun ne
  voit que sa propre cible.
- **Sauvegarde** : tout est dans le volume `secret-santa-data` (`santa.db` +
  `uploads/`). `santa.db` contient aussi les sessions de connexion, jetons du
  fournisseur compris : une copie de la base se protège comme un secret.
