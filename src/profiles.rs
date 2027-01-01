use crate::model::{AppSettings, ClusterInfo, ClusterProfile, Profile};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StoredConfig {
    pub settings: AppSettings,
    pub custom_profiles: Vec<Profile>,
}

fn config_path() -> PathBuf {
    if let Some(proj) = ProjectDirs::from("org", "local", "cpupower-mobile") {
        proj.config_dir().join("config.toml")
    } else {
        PathBuf::from("cpupower-mobile.toml")
    }
}

/// Charge la configuration locale.
///
/// Un fichier illisible ou invalide n'est jamais écrasé en silence : la fonction
/// retourne la configuration par défaut **et** le message d'erreur, à charge de
/// l'appelant de prévenir l'utilisateur avant toute nouvelle écriture.
pub fn load_config() -> (StoredConfig, Option<String>) {
    load_config_from(&config_path())
}

fn load_config_from(path: &Path) -> (StoredConfig, Option<String>) {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (StoredConfig::default(), None);
        }
        Err(e) => {
            return (
                StoredConfig::default(),
                Some(format!("Lecture de {} impossible : {e}", path.display())),
            );
        }
    };
    match toml::from_str(&raw) {
        Ok(cfg) => (cfg, None),
        Err(e) => (
            StoredConfig::default(),
            Some(format!(
                "{} est illisible ({e}) : profils et réglages ne sont pas chargés. \
                 Le fichier est conservé tel quel.",
                path.display()
            )),
        ),
    }
}

pub fn save_config(cfg: &StoredConfig) -> Result<PathBuf, String> {
    save_config_to(cfg, &config_path())
}

fn save_config_to(cfg: &StoredConfig, path: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Création dossier config: {e}"))?;
    }
    let raw = toml::to_string_pretty(cfg).map_err(|e| format!("Sérialisation TOML: {e}"))?;

    // Écriture atomique : un fichier temporaire dans le même dossier puis `rename`,
    // pour qu'une coupure d'alimentation ne laisse jamais un config.toml tronqué.
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::Builder::new()
        .prefix(".config-")
        .suffix(".toml.tmp")
        .tempfile_in(dir)
        .map_err(|e| format!("Création du fichier temporaire: {e}"))?;
    use std::io::Write;
    temporary
        .write_all(raw.as_bytes())
        .map_err(|e| format!("Écriture config: {e}"))?;
    temporary
        .flush()
        .map_err(|e| format!("Synchronisation config: {e}"))?;
    temporary
        .persist(path)
        .map_err(|e| format!("Remplacement de {}: {}", path.display(), e.error))?;
    Ok(path.to_path_buf())
}

/// Profils intégrés disponibles par défaut.
pub fn builtin_profiles() -> Vec<Profile> {
    vec![
        Profile {
            name: "Éco".to_string(),
            description: "Autonomie maximale, fréquence plafonnée à ~60 %.".to_string(),
            builtin: true,
            default_governor: "powersave".to_string(),
            default_min_pct: Some(0),
            default_max_pct: Some(60),
            clusters: BTreeMap::new(),
        },
        Profile {
            name: "Équilibré".to_string(),
            description: "Réglage quotidien nominal (schedutil, plage complète).".to_string(),
            builtin: true,
            default_governor: "schedutil".to_string(),
            default_min_pct: Some(0),
            default_max_pct: Some(100),
            clusters: BTreeMap::new(),
        },
        Profile {
            name: "Performance".to_string(),
            description: "Réactivité maximale sur tous les clusters.".to_string(),
            builtin: true,
            default_governor: "performance".to_string(),
            default_min_pct: Some(40),
            default_max_pct: Some(100),
            clusters: BTreeMap::new(),
        },
    ]
}

/// Résout le governor + min/max kHz à appliquer sur un cluster donné pour un profil.
pub fn resolve_profile_for_cluster(profile: &Profile, cluster: &ClusterInfo) -> ClusterProfile {
    if let Some(exact) = profile.clusters.get(&cluster.cpulist) {
        let gov = if cluster.available_governors.contains(&exact.governor) {
            exact.governor.clone()
        } else {
            cluster.governor.clone()
        };
        let min_f = cluster.snap_freq(exact.min_freq_khz);
        let max_f = cluster.snap_freq(exact.max_freq_khz).max(min_f);
        return ClusterProfile {
            governor: gov,
            min_freq_khz: min_f,
            max_freq_khz: max_f,
        };
    }

    let gov = if cluster
        .available_governors
        .contains(&profile.default_governor)
    {
        profile.default_governor.clone()
    } else if cluster
        .available_governors
        .contains(&"schedutil".to_string())
    {
        "schedutil".to_string()
    } else {
        cluster.governor.clone()
    };

    let span = cluster.hw_max_khz.saturating_sub(cluster.hw_min_khz);
    let min_pct = profile.default_min_pct.unwrap_or(0).min(100) as u64;
    let max_pct = profile.default_max_pct.unwrap_or(100).min(100) as u64;
    let target_min = cluster.hw_min_khz + (span * min_pct) / 100;
    let target_max = cluster.hw_min_khz + (span * max_pct) / 100;
    let min_f = cluster.snap_freq(target_min);
    let max_f = cluster.snap_freq(target_max).max(min_f);

    ClusterProfile {
        governor: gov,
        min_freq_khz: min_f,
        max_freq_khz: max_f,
    }
}

/// Génère le contenu de `/etc/default/cpupower-service.conf`.
///
// Le script `/usr/lib/systemd/scripts/cpupower` (paquet Arch `cpupower`) lit
// `GOVERNOR`, `MIN_FREQ`, `MAX_FREQ` (majuscules) et applique un seul trio via
// `cpupower frequency-set` sans `-c` : il ne peut donc pas exprimer une limite
// différente par cluster. On écrit donc une fenêtre commune valide pour tous les
// clusters (intersection des plages), ou seulement le governor si elle est vide.
pub fn build_cpupower_service_conf(clusters: &[ClusterInfo]) -> String {
    let mut out = String::from(
        "# Généré par cpupower-mobile (Arch Linux ARM / Plasma Mobile)\n\
         # Variables lues par /usr/lib/systemd/scripts/cpupower.\n",
    );

    if clusters.is_empty() {
        out.push_str("# Aucun cluster cpufreq détecté : rien à persister.\n");
        return out;
    }

    if let Some(gov) = common_governor(clusters) {
        out.push_str(&format!("GOVERNOR='{gov}'\n"));
    } else {
        out.push_str("# GOVERNOR absent : aucun governor commun à tous les clusters.\n");
    }

    match common_frequency_window(clusters) {
        Some((min_khz, max_khz)) => {
            out.push_str(&format!(
                "MIN_FREQ='{min_khz}kHz'\nMAX_FREQ='{max_khz}kHz'\n"
            ));
        }
        None => {
            out.push_str(
                "# Plage commune vide : les clusters ont des plages trop différentes\n\
                 # pour un seul couple min/max. Seul le governor est persisté.\n",
            );
        }
    }

    if clusters.len() > 1 {
        out.push_str("# Réglages par cluster (non exprimables par cpupower.service) :\n");
        for c in clusters {
            out.push_str(&format!(
                "#   CPU {} : {} {}–{}\n",
                c.cpulist,
                c.governor,
                ClusterInfo::format_freq(c.min_freq_khz),
                ClusterInfo::format_freq(c.max_freq_khz),
            ));
        }
    }
    out
}

/// Governor commun à tous les clusters, priorité au premier cluster.
fn common_governor(clusters: &[ClusterInfo]) -> Option<String> {
    let first = clusters.first()?;
    if clusters.iter().all(|c| {
        c.available_governors.is_empty() || c.available_governors.contains(&first.governor)
    }) {
        return Some(first.governor.clone());
    }
    clusters
        .iter()
        .flat_map(|c| c.available_governors.iter())
        .find(|gov| {
            clusters
                .iter()
                .all(|c| c.available_governors.is_empty() || c.available_governors.contains(gov))
        })
        .cloned()
}

/// Fenêtre de fréquences commune : `[max(min), min(max)]`, `None` si elle est vide.
fn common_frequency_window(clusters: &[ClusterInfo]) -> Option<(u64, u64)> {
    let min_khz = clusters.iter().map(|c| c.min_freq_khz).max()?;
    let max_khz = clusters.iter().map(|c| c.max_freq_khz).min()?;
    (min_khz <= max_khz).then_some((min_khz, max_khz))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(cpulist: &str, governor: &str, min_khz: u64, max_khz: u64) -> ClusterInfo {
        ClusterInfo {
            id: cpulist
                .split('-')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            cpulist: cpulist.to_string(),
            cpus: Vec::new(),
            label: format!("Cluster CPU {cpulist}"),
            driver: "qcom-cpufreq-hw".to_string(),
            cur_freq_khz: Some(min_khz),
            min_freq_khz: min_khz,
            max_freq_khz: max_khz,
            hw_min_khz: min_khz,
            hw_max_khz: max_khz,
            // Paliers grossiers (25 %, 50 %, 60 %, 75 %) pour tester l'alignement.
            available_freqs_khz: vec![
                min_khz,
                min_khz + (max_khz - min_khz) / 4,
                min_khz + (max_khz - min_khz) / 2,
                min_khz + 3 * (max_khz - min_khz) / 5,
                min_khz + 3 * (max_khz - min_khz) / 4,
                max_khz,
            ],
            governor: governor.to_string(),
            available_governors: vec![
                "powersave".to_string(),
                "schedutil".to_string(),
                "performance".to_string(),
            ],
        }
    }

    /// Valeurs effectivement lues par `/usr/lib/systemd/scripts/cpupower`.
    fn env_pairs(conf: &str) -> BTreeMap<String, String> {
        conf.lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| {
                (
                    k.trim().to_string(),
                    v.trim().trim_matches('\'').to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn service_conf_uses_the_variable_names_the_script_reads() {
        let clusters = vec![cluster("0-3", "schedutil", 300_000, 1_800_000)];
        let conf = build_cpupower_service_conf(&clusters);
        let env = env_pairs(&conf);

        assert!(env.contains_key("GOVERNOR"), "conf générée :\n{conf}");
        assert!(env.contains_key("MIN_FREQ"), "conf générée :\n{conf}");
        assert!(env.contains_key("MAX_FREQ"), "conf générée :\n{conf}");
        // Les noms en minuscules étaient ignorés par le script (aucune commande lancée).
        assert!(!env.contains_key("governor"), "conf générée :\n{conf}");
        assert!(!env.contains_key("min_freq"), "conf générée :\n{conf}");
        assert_eq!(env["GOVERNOR"], "schedutil");
        assert_eq!(env["MIN_FREQ"], "300000kHz");
        assert_eq!(env["MAX_FREQ"], "1800000kHz");
    }

    #[test]
    fn service_conf_never_writes_limits_outside_a_cluster_range() {
        // Réglages « Éco » : chaque cluster a des limites différentes.
        let clusters = vec![
            cluster("0-3", "powersave", 300_000, 1_080_000),
            cluster("4-6", "powersave", 710_400, 1_440_000),
            cluster("7", "powersave", 844_800, 1_804_800),
        ];
        let env = env_pairs(&build_cpupower_service_conf(&clusters));
        let min: u64 = env["MIN_FREQ"].trim_end_matches("kHz").parse().unwrap();
        let max: u64 = env["MAX_FREQ"].trim_end_matches("kHz").parse().unwrap();

        // La fenêtre écrite doit être valide pour *tous* les clusters.
        for c in &clusters {
            assert!(
                min >= c.hw_min_khz && max <= c.hw_max_khz && min <= max,
                "min={min} max={max} hors plage pour CPU {}",
                c.cpulist
            );
        }
        assert_eq!(min, 844_800);
        assert_eq!(max, 1_080_000);
    }

    #[test]
    fn service_conf_falls_back_to_governor_only_when_window_is_empty() {
        let clusters = vec![
            cluster("0-3", "schedutil", 1_200_000, 1_800_000),
            cluster("7", "schedutil", 844_800, 1_000_000),
        ];
        let conf = build_cpupower_service_conf(&clusters);
        let env = env_pairs(&conf);
        assert_eq!(env["GOVERNOR"], "schedutil");
        assert!(!env.contains_key("MIN_FREQ"), "conf générée :\n{conf}");
        assert!(!env.contains_key("MAX_FREQ"), "conf générée :\n{conf}");
    }

    #[test]
    fn service_conf_lists_per_cluster_values_as_comments() {
        let clusters = vec![
            cluster("0-3", "powersave", 300_000, 1_080_000),
            cluster("7", "performance", 844_800, 2_841_600),
        ];
        let conf = build_cpupower_service_conf(&clusters);
        assert!(
            conf.contains("CPU 0-3 : powersave"),
            "conf générée :\n{conf}"
        );
        assert!(
            conf.contains("CPU 7 : performance"),
            "conf générée :\n{conf}"
        );
    }

    #[test]
    fn service_conf_without_clusters_writes_only_comments() {
        let conf = build_cpupower_service_conf(&[]);
        assert!(env_pairs(&conf).is_empty(), "conf générée :\n{conf}");
    }

    #[test]
    fn legacy_config_without_settings_key_keeps_profiles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        // Fichier écrit par une version antérieure : pas de section [settings].
        fs::write(
            &path,
            r#"
[[custom_profiles]]
name = "Nuit"
description = "test"
default_governor = "powersave"
default_min_pct = 0
default_max_pct = 60
"#,
        )
        .expect("write");

        let (cfg, error) = load_config_from(&path);
        assert!(error.is_none(), "erreur inattendue : {error:?}");
        assert_eq!(cfg.custom_profiles.len(), 1);
        assert_eq!(cfg.custom_profiles[0].name, "Nuit");
        assert_eq!(cfg.settings.refresh_secs, 1.0);
    }

    #[test]
    fn unknown_settings_keys_are_tolerated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[settings]\nrefresh_secs = 2.0\nfuture_option = true\n",
        )
        .expect("write");
        let (cfg, error) = load_config_from(&path);
        assert!(error.is_none(), "erreur inattendue : {error:?}");
        assert_eq!(cfg.settings.refresh_secs, 2.0);
    }

    #[test]
    fn broken_config_is_reported_and_not_overwritten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, "ceci n'est pas du toml [[[").expect("write");

        let (cfg, error) = load_config_from(&path);
        assert!(cfg.custom_profiles.is_empty());
        assert!(error.is_some(), "l'erreur doit être remontée à l'UI");
        // Le fichier d'origine doit rester intact tant que l'utilisateur n'écrit rien.
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "ceci n'est pas du toml [[["
        );
    }

    #[test]
    fn save_is_atomic_and_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let cfg = StoredConfig {
            settings: AppSettings {
                refresh_secs: 2.0,
                ..AppSettings::default()
            },
            custom_profiles: vec![Profile {
                name: "Nuit".to_string(),
                description: "desc".to_string(),
                builtin: false,
                default_governor: "powersave".to_string(),
                default_min_pct: Some(0),
                default_max_pct: Some(60),
                clusters: BTreeMap::new(),
            }],
        };
        save_config_to(&cfg, &path).expect("save");

        let (loaded, error) = load_config_from(&path);
        assert!(error.is_none());
        assert_eq!(loaded.custom_profiles.len(), 1);
        assert_eq!(loaded.custom_profiles[0].name, "Nuit");
        assert_eq!(loaded.settings.refresh_secs, 2.0);

        // Aucun fichier temporaire ne doit rester derrière soi.
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "config.toml")
            .collect();
        assert!(leftovers.is_empty(), "fichiers temporaires : {leftovers:?}");
    }

    #[test]
    fn resolve_profile_respects_percentages_and_governor_support() {
        let profile = Profile {
            name: "Éco".to_string(),
            description: String::new(),
            builtin: true,
            default_governor: "powersave".to_string(),
            default_min_pct: Some(0),
            default_max_pct: Some(60),
            clusters: BTreeMap::new(),
        };
        let c = cluster("0-3", "schedutil", 300_000, 1_800_000);
        let resolved = resolve_profile_for_cluster(&profile, &c);
        assert_eq!(resolved.governor, "powersave");
        assert_eq!(resolved.min_freq_khz, 300_000);
        assert_eq!(resolved.max_freq_khz, 1_200_000);
        assert!(resolved.min_freq_khz <= resolved.max_freq_khz);

        // Governor non supporté -> on garde celui du cluster.
        let profile_unknown = Profile {
            default_governor: "nonexistent".to_string(),
            ..profile
        };
        let resolved = resolve_profile_for_cluster(&profile_unknown, &c);
        assert_eq!(resolved.governor, "schedutil");
    }
}
