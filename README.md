# AFK Pick

Lance ta file dans League of Legends et va faire autre chose. AFK Pick accepte la partie,
bannit et choisit ton champion à ta place, selon le rôle que tu reçois.

## Installer

1. Télécharge **[afk-pick.exe](https://github.com/Frybex/afk-pick/releases/latest/download/afk-pick.exe)**.
2. Double-clique dessus. Si Windows affiche « Windows a protégé votre ordinateur », clique sur
   **Informations complémentaires**, puis **Exécuter quand même** (le programme n'est pas signé par un éditeur payant).
3. Choisis le dossier et les raccourcis (menu Démarrer, bureau), puis **Installer**.

Pour vérifier ton téléchargement, compare son empreinte à celle écrite sur la
[page de la version](https://github.com/Frybex/afk-pick/releases/latest) : dans PowerShell, `Get-FileHash afk-pick.exe`.

Ensuite, pour le rouvrir, tape « AFK Pick » dans la recherche Windows. Relancer le fichier téléchargé
ouvre aussi la version installée. Tes réglages sont rangés à part, dans `%APPDATA%\AFK Pick`.

Quand tu fermes la fenêtre, AFK Pick continue dans l'icône de la couronne à côté
de l'horloge : un clic rouvre la fenêtre, clic droit puis **Quitter** pour l'arrêter.

## Jouer

- En haut à gauche, tes **deux rôles** : clique sur celui qui est allumé pour le changer. AFK Pick les règle aussi dans le salon.
- Pour chaque rôle, tes champions **du préféré au moins préféré** : glisse les portraits pour changer l'ordre. S'il est banni ou pris, on passe au suivant.
  Le bouton **+** en ajoute un, la croix sur un portrait le retire.
- Si le jeu te met à un autre rôle (autofill), AFK Pick prend dans tes champions du rôle 1, puis du rôle 2.
- **Skin** : clique sur le portrait du champion affiché, ou clic droit sur n'importe lequel. AFK Pick met ce skin une fois le champion verrouillé.
- **Sorts et runes** : sous le nom du champion. Clique pour les changer. Sans choix de ta part, les runes sont les premières
  recommandées par le jeu et les sorts restent ceux du client.
  Pendant la sélection, **Modifier** sous une proposition du jeu change ses runes pour cette partie.
  Le crayon à côté d'une de tes pages la modifie, et League l'enregistre pour de bon.
- **Bans** : dans l'ordre. Si le premier est déjà banni ou qu'un allié veut le jouer, il passe au suivant : mets-en 2 ou 3.
- **Lancer la file** lance la recherche dans le mode écrit à côté. En groupe, seul le chef peut la lancer, mais tout le monde peut l'annuler.
- **Automatique** : quatre interrupteurs pour accepter la partie, bannir, choisir ton champion et cacher le launcher de League.
  Ce qui est éteint, tu le fais toi-même dans AFK Pick.
- **Amis** : invite, rejoins un groupe, range tes amis dans des dossiers.
- **Messages** : lis tes messages League et réponds. Une pastille sur l'onglet compte ceux que tu n'as pas lus.

Quand la sélection commence, AFK Pick l'affiche en entier : bans, champions, échanges, skins, chromas, sorts et runes, et le banc en ARAM.
À la fin de la partie, clique sur **Continuer** dans le jeu : AFK Pick te propose de rendre honneur aux joueurs, te ramène dans ton groupe, puis l'historique s'ouvre sur la partie que tu viens de jouer.
Dans une partie ouverte, clique sur un joueur pour voir ses 20 dernières parties ; **Retour** te ramène à la tienne.

**Cacher le launcher LoL** ferme la fenêtre de League, qui continue de tourner derrière. **Ouvrir League** la rouvre et éteint l'interrupteur : rallume-le pour la recacher.
Launcher caché, AFK Pick joue lui-même les sons de League : partie trouvée, ton tour de bannir, bans, choix, voix du champion verrouillé, échanges.
Dans les réglages, **Sons** les coupe ou règle leur volume. Quand la partie se charge et que tu n'es plus devant ton PC, un son te rappelle aussi.

**Changer de compte** (clique sur ton nom) : AFK Pick ferme League, te déconnecte et affiche le
Riot Client ; dès que tu es connecté à l'autre compte, League s'ouvre tout seul.

Quand la partie se lance, la fenêtre d'AFK Pick se réduit ; elle revient à la fin de la partie.

En sélection, AFK Pick pré-choisit ton champion dès les premières secondes (tes alliés le voient et ne le bannissent pas),
puis bannit et verrouille à ton tour, après quelques secondes comme un humain, sans jamais laisser filer le temps.

Si tu es devant ton écran, tu gardes la main : un champion ou un ban que tu choisis toi-même est respecté.

## Mises à jour

AFK Pick se met à jour tout seul (au lancement, quand tu rouvres sa fenêtre, et toutes les quatre heures), jamais pendant
une file ou une sélection. Chaque mise à jour est signée : le programme refuse tout fichier
qui ne vient pas de l'auteur.

Tu préfères décider ? Éteins « Installer les mises à jour automatiquement » dans les réglages (la roue crantée) :
AFK Pick ne cherche alors plus rien tout seul, et le bouton « Chercher une mise à jour » reste là.

## Désinstaller

1. Dans les réglages (la roue crantée), éteins « Lancer AFK Pick au démarrage du PC » et « Ouvrir AFK Pick quand League se lance »,
   si tu les avais allumés.
2. Clic droit sur l'icône de la couronne près de l'horloge, puis **Quitter**.
3. Supprime le dossier d'installation (`%LOCALAPPDATA%\Programs\AFK Pick`, sauf si tu en as choisi un autre)
   et les raccourcis « AFK Pick » du menu Démarrer et du bureau.
4. Pour effacer aussi tes réglages et les images gardées : supprime `%APPDATA%\AFK Pick` et `%LOCALAPPDATA%\AFK Pick`.
   Les images que tu as enregistrées restent dans ton dossier Images, sous « AFK Pick ».

## Confidentialité

AFK Pick n'a ni compte, ni publicité, ni statistiques, et n'envoie rien à son auteur. Il parle au client League et au
Riot Client installés sur ton PC, et se connecte à deux services sur Internet :

- `raw.communitydragon.org`, pour télécharger les noms, les images, les logos et les sons du jeu ;
- `github.com`, pour chercher et télécharger les mises à jour (la recherche automatique s'éteint dans les réglages).
  GitHub envoie les fichiers depuis son adresse `release-assets.githubusercontent.com`.

« Signaler un bug » ouvre une page de GitHub dans ton navigateur, avec le numéro de version d'AFK Pick déjà rempli.

Comme tout site, ces services voient ton adresse IP. Voir la [politique de confidentialité de GitHub](https://docs.github.com/fr/site-policy/privacy-policies/github-general-privacy-statement).

## Code signing policy

Le `.exe` n'a pas encore de signature Windows. Une candidature au programme gratuit de
[SignPath Foundation](https://signpath.org/) pour les projets open source est en cours : rien n'est accordé à ce jour.

Si la candidature est acceptée, voici ce qui s'appliquera :

> Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/)

- Auteur, relecteur et responsable des signatures : [Frybex](https://github.com/Frybex)
- Confidentialité : voir ci-dessus

## Un bug, une idée ?

[Signale un bug](https://github.com/Frybex/afk-pick/issues/new?template=bug.yml) ou [propose une idée](https://github.com/Frybex/afk-pick/issues/new/choose).
Il faut un compte GitHub (gratuit). Pour une faille de sécurité, écris [en privé](https://github.com/Frybex/afk-pick/security/advisories/new).

## Comment ça marche

AFK Pick parle au client League par son API locale (la même que Mimic, Porofessor ou Blitz).
Il ne touche jamais au jeu lui-même. C'est un seul `.exe` d'environ 1,5 Mo, écrit en Rust, qui
n'utilise presque rien : quelques Mo de mémoire et pas de processeur en attente.

AFK Pick n'est pas approuvé par Riot Games. Les règles de Riot visent les programmes qui agissent
à la place du joueur : accepter, bannir ou choisir automatiquement peut donc entraîner une sanction
sur ton compte. Tu l'utilises à tes risques.

AFK Pick is not endorsed by Riot Games and does not reflect the views or opinions of Riot Games
or anyone officially involved in producing or managing Riot Games properties. Riot Games and all
associated properties are trademarks or registered trademarks of Riot Games, Inc.

## Pour les développeurs

```
cargo test --release
cargo build --release          # target\release\afk-pick.exe (lance-le avec --here pour sauter l'installation)
```

Les polices Inter, Cinzel et Barlow Condensed (`assets/*.woff2`) sont sous licence SIL Open Font License 1.1, voir `assets/INTER-OFL.txt`, `assets/CINZEL-OFL.txt` et `assets/BARLOW-OFL.txt`. Les icônes de l'engrenage et du dossier viennent de [Lucide](https://lucide.dev) (licence ISC, voir `assets/LUCIDE-ISC.txt`).

Aucune image, aucun logo et aucun son de Riot Games n'est rangé dans le programme. Les logos des rôles et des runes, les images et les sons du jeu viennent du client League ou de sa copie publique, CommunityDragon. Ils sont téléchargés à l'usage, gardés sur ton PC, et appartiennent à Riot Games. Tant qu'un logo n'a pas pu être téléchargé, AFK Pick écrit le nom à la place.
