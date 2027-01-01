# cpupower-mobile

Interface tactile **Rust + egui** (thème sombre OLED, pensée pour **Plasma Mobile / Wayland**) pilotant `cpupower` sur **Arch Linux ARM AArch64**, notamment sur OnePlus 8 / SM8250.

La v1 fournit dès le départ les quatre onglets complets : **Profils**, **Clusters & fréquences**, **Idle** et **Réglages**. Le backend réel utilise la CLI `cpupower` et `pkexec`/Polkit ; un backend simulé est disponible pour les essais sur PC.

## Installation sur Arch Linux ARM

Installe les outils de compilation puis clone le dépôt :

```bash
sudo pacman -S --needed base-devel git rust cargo
git clone https://github.com/rakmahefa/cpupower-mobile.git
cd cpupower-mobile
(cd packaging/arch && makepkg -si)
```

Le paquet déclare `cpupower` et `polkit` comme dépendances, ainsi que les bibliothèques runtime Wayland/X11/OpenGL. La dépendance `cpupower` est satisfaite par le paquet Arch nommé `cpupower` (par exemple `cpupower-7.4-1` sur ton installation).

Pour compiler sans installer :

```bash
cargo build --release
```

Pour lancer depuis Plasma Mobile ou un terminal :

```bash
cpupower-mobile
```

## Polkit et privilèges

Le paquet installe uniquement l'action Polkit `org.local.cpupower-mobile.exec`. Les actions `cpupower` demandent une authentification administrateur via `pkexec`. Aucune règle Polkit accordant automatiquement les droits au groupe `wheel` n'est installée : cela évite de transformer une règle d'élévation en autorisation sans mot de passe.

Les commandes de modification sont lancées avec des arguments séparés, sans shell intermédiaire. La fonction d'écriture de `cpupower.service` utilise un fichier temporaire créé de manière exclusive, puis appelle `pkexec install` et `pkexec systemctl` séparément.

## Sécurité et comportement matériel

- L'application ne change pas les fréquences, governors ou états Idle à son installation ou à son démarrage : une modification matérielle intervient seulement après une action explicite dans l'interface.
- Le bouton « Écrire & Activer » dans Réglages modifie `/etc/default/cpupower-service.conf` et active `cpupower.service`. Le bouton « Désactiver » désactive ce service ; ces actions restent explicites et authentifiées.
- La désinstallation ne désactive pas `cpupower.service`, ne restaure pas arbitrairement les fréquences et ne supprime pas `/etc/default/cpupower-service.conf`. Cet état système peut être partagé avec une configuration cpupower indépendante de l'application.
- Les profils et préférences utilisateur sont conservés dans `~/.config/cpupower-mobile/config.toml` après désinstallation.

## Persistance au démarrage : ce que `cpupower.service` sait faire

`/usr/lib/systemd/scripts/cpupower` (paquet Arch `cpupower`) lit `GOVERNOR`, `MIN_FREQ` et `MAX_FREQ` puis lance **une seule** commande `cpupower frequency-set`, sans `-c`. Une seule paire min/max est donc applicable à toutes les policies.

L'application écrit en conséquence une fenêtre de fréquences **commune** : `MIN_FREQ` = le plus grand des minima de cluster, `MAX_FREQ` = le plus petit des maxima. Cette fenêtre est valide pour tous les clusters, donc la commande de démarrage ne peut pas être rejetée par le noyau. Si les plages ne se recoupent pas (par exemple `Performance`, où chaque cluster est bridé à son propre maximum), seule la ligne `GOVERNOR` est écrite et les limites par cluster sont conservées en commentaire dans le fichier.

Pour une persistance réellement par cluster, il faudrait un script propre au paquet lancé par `cpupower.service` (une commande `cpupower -c <cpulist> frequency-set` par cluster) : c'est hors du périmètre de cette application, qui n'écrit qu'un fichier d'environnement.

## Tests

`cargo test` couvre les parseurs de sortie `cpupower` (sortie réelle d'un OnePlus 8 et d'un hôte sans cpufreq), la génération de la configuration systemd, le chargement tolérant des fichiers TOML, l'écriture atomique, le backend simulé et le thread de fond (dont un test qui vérifie qu'aucune requête ne bloque l'appelant).

## CI et artefacts

Le workflow `.github/workflows/ci.yml` utilise un runner GitHub-hosted **Linux ARM64 natif** (`ubuntu-24.04-arm`) et construit dans un environnement Arch Linux ARM AArch64. Il vérifie le formatage (`cargo fmt --check`), fait échouer le job sur tout avertissement Clippy, exécute la suite de tests Rust et produit :

- le paquet installable `cpupower-mobile-*.pkg.tar.zst` ;
- le binaire `target/release/cpupower-mobile` ;
- le `Cargo.lock` verrouillé (versionné dans le dépôt, donc build reproductible).

Les fichiers sont publiés comme artefact GitHub Actions pour chaque push sur `main`, pull request vers `main` et exécution manuelle. Les artefacts sont conservés 30 jours.

Le dépôt public est disponible à l'adresse https://github.com/rakmahefa/cpupower-mobile.

## Architecture du projet

- `src/main.rs` — point d'entrée `eframe`/`egui` (`glow`, `wayland`, `x11`).
- `src/model.rs` — modèles (clusters, profils, états Idle, réglages, journal).
- `src/backend.rs` — backend `cpupower` (`LC_ALL=C`, `pkexec`, lecture sysfs thermique et `/proc/stat`) et `MockBackend`.
- `src/worker.rs` — thread de fond : toutes les commandes `cpupower`/`pkexec`/`systemctl` y sont exécutées, l'interface ne bloque jamais.
- `src/profiles.rs` — chargement/sauvegarde TOML (écriture atomique) des profils et génération de la configuration cpupower.
- `src/app.rs` — interface mobile OLED et ses quatre onglets.
- `packaging/` — lanceur `.desktop` Plasma Mobile et action Polkit.
- `packaging/arch/PKGBUILD`, `packaging/arch/cpupower-mobile.install` — paquet Arch Linux ARM et messages de cycle de vie.
