# AFK Pick

Lance ta file dans League of Legends et va faire autre chose. AFK Pick accepte la partie,
bannit et choisit ton champion à ta place, selon le rôle que tu reçois.

## Installer

1. Télécharge **[afk-pick.exe](https://github.com/Frybex/afk-pick/releases/latest/download/afk-pick.exe)**.
2. Double-clique dessus. Si Windows affiche « Windows a protégé votre ordinateur », clique sur
   **Informations complémentaires**, puis **Exécuter quand même** (le programme n'est pas signé par un éditeur payant).
3. Choisis le dossier et les raccourcis (menu Démarrer, bureau), puis **Installer**.

Ensuite, pour le rouvrir, tape « AFK Pick » dans la recherche Windows. Relancer le fichier téléchargé
ouvre aussi la version installée. Tes réglages sont rangés à part, dans `%APPDATA%\AFK Pick`.

Quand tu fermes la fenêtre, AFK Pick continue dans l'icône du trône à côté
de l'horloge : un clic rouvre la fenêtre, clic droit puis **Quitter** pour l'arrêter.

## Régler

- **Rôle 1 et Rôle 2** : clique sur un rôle pour le changer. AFK Pick les règle aussi dans le salon.
- Pour chaque rôle, tes champions **du préféré au moins préféré** (glisse-les pour changer l'ordre). S'il est banni ou pris, on passe au suivant.
  Tape le début d'un nom puis **Tab** (ou Entrée) pour ajouter le premier proposé.
- Si le jeu te met à un autre rôle (autofill), AFK Pick prend dans tes champions du rôle 1, puis du rôle 2.
- **Runes** : la petite icône à côté de chaque champion. Par défaut, les premières runes recommandées par le jeu ;
  clique dessus pour prendre une de tes pages. AFK Pick les met dès que ton champion est pré-choisi. **Pas de runes auto** (en bas de ce menu) laisse les runes
  tranquilles pour tous tes champions, si tu utilises une autre appli pour ça.
- **Sorts** : les deux petites cases à gauche des runes. Clique, choisis ton **D** puis ton **F** ;
  AFK Pick les met dès que ton champion est verrouillé. Vide : il garde ceux du client.
  En bas du menu, **Saut éclair sur D / F** le met toujours sur ta touche, pour tous tes champions.
  En jungle, Châtiment est toujours mis ; à un autre poste, il est remplacé par le sort conseillé par le jeu.
- **Bans** : dans l'ordre. Si le 1er est déjà banni ou qu'un allié veut le jouer, il passe au suivant : mets-en 2 ou 3.
  Par défaut : Maître Yi.
- Le gros bouton **Lancer la file** lance la recherche depuis ton salon (et **Annuler** l'arrête).
  En groupe, seul le chef peut la lancer, mais tout le monde peut l'annuler.
- Au-dessus du bouton, **Activé / Désactivé** : un clic l'arrête (il ne fait plus rien, fenêtre grisée)
  ou le remet en marche.

**Changer de compte** (les deux flèches, à droite de ton nom) : AFK Pick ferme League, te déconnecte et affiche le
Riot Client ; dès que tu es connecté à l'autre compte, League s'ouvre tout seul. L'icône de gauche rouvre juste le Riot Client.

Quand la partie se lance, la fenêtre d'AFK Pick se réduit ; elle revient à la fin de la partie.

En sélection, AFK Pick pré-choisit ton champion dès les premières secondes (tes alliés le voient et ne le bannissent pas),
puis bannit et verrouille à ton tour, après quelques secondes comme un humain, sans jamais laisser filer le temps.

Si tu es devant ton écran, tu gardes la main : un champion ou un ban que tu choisis toi-même est respecté.

## Mises à jour

AFK Pick se met à jour tout seul (au lancement, quand tu rouvres sa fenêtre, et toutes les quatre heures), jamais pendant
une file ou une sélection. Chaque mise à jour est signée : le programme refuse tout fichier
qui ne vient pas de l'auteur.

Tu préfères décider ? Éteins « Mises à jour automatiques » dans les réglages (la roue crantée) :
AFK Pick ne cherche alors plus rien tout seul, et le bouton « Chercher une mise à jour » reste là.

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

Les polices Inter et Cinzel (`assets/*.woff2`) sont sous licence SIL Open Font License 1.1, voir `assets/INTER-OFL.txt` et `assets/CINZEL-OFL.txt`. Les logos des rôles sont ceux du jeu (copie publique de CommunityDragon), rangés dans le programme.
