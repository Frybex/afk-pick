# AFK Pick

Lance ta file dans League of Legends et va faire autre chose. AFK Pick accepte la partie,
bannit et choisit ton champion à ta place, selon le rôle que tu reçois.

## Installer

1. Télécharge **[afk-pick.exe](https://github.com/Frybex/afk-pick/releases/latest/download/afk-pick.exe)**.
2. Mets-le dans un dossier à toi (par exemple `Documents\AFK Pick`) : tes réglages seront enregistrés à côté.
3. Double-clique dessus. Si Windows affiche « Windows a protégé votre ordinateur », clique sur
   **Informations complémentaires**, puis **Exécuter quand même** (le programme n'est pas signé par un éditeur payant).

La page de réglages s'ouvre dans ton navigateur. Ensuite, AFK Pick vit dans l'icône turquoise
à côté de l'horloge : un clic rouvre la page, clic droit puis **Quitter** pour l'arrêter.

## Régler

- **Rôle 1 et Rôle 2** : tes deux rôles. AFK Pick les règle aussi dans le salon.
- Pour chaque rôle, tes champions **du préféré au moins préféré**. S'il est banni ou pris, on passe au suivant.
- **Si autofill** : les champions à prendre si on te donne un autre rôle.
- **À bannir** : tes bans dans l'ordre. AFK Pick ne bannit jamais un champion qu'un allié veut jouer.
- Le bouton **Activé / En pause** en haut arrête tout sans fermer le programme.

Si tu es devant ton écran, tu gardes la main : un champion ou un ban que tu choisis toi-même est respecté.

## Mises à jour

AFK Pick se met à jour tout seul (au lancement, puis toutes les 3 heures), jamais pendant
une file ou une sélection. Chaque mise à jour est signée : le programme refuse tout fichier
qui ne vient pas de l'auteur.

## Comment ça marche

AFK Pick parle au client League par son API locale (la même que Mimic, Porofessor ou Blitz).
Il ne touche jamais au jeu lui-même. C'est un seul `.exe` d'environ 500 Ko, écrit en Rust, qui
n'utilise presque rien : quelques Mo de mémoire et pas de processeur en attente.

AFK Pick n'est ni créé ni approuvé par Riot Games. Riot tolère l'acceptation automatique,
mais le choix automatique de champion reste une zone grise : utilise-le à tes risques.

## Pour les développeurs

```
cargo test --release
cargo build --release          # target\release\afk-pick.exe
python tools/release.py "Ce qui change"   # publie une version (clé de signature requise)
```

Les polices Inter et Cinzel (`assets/*.woff2`) sont sous licence SIL Open Font License 1.1, voir `assets/INTER-OFL.txt` et `assets/CINZEL-OFL.txt`. Les logos des rôles sont ceux du jeu, chargés depuis CommunityDragon.
