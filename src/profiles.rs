use crate::model::{AppSettings, ClusterInfo, ClusterProfile, Profile};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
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

pub fn load_config() -> StoredConfig {
    let path = config_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return StoredConfig::default();
    };
    toml::from_str(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &StoredConfig) -> Result<PathBuf, String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Création dossier config: {e}"))?;
    }
    let raw = toml::to_string_pretty(cfg).map_err(|e| format!("Sérialisation TOML: {e}"))?;
    fs::write(&path, raw).map_err(|e| format!("Écriture config: {e}"))?;
    Ok(path)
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

    let gov = if cluster.available_governors.contains(&profile.default_governor) {
        profile.default_governor.clone()
    } else if cluster.available_governors.contains(&"schedutil".to_string()) {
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

/// Génère le contenu de `/etc/default/cpupower-service.conf` depuis l'état des clusters.
pub fn build_cpupower_service_conf(clusters: &[ClusterInfo]) -> String {
    let first = clusters.first();
    let gov = first.map(|c| c.governor.as_str()).unwrap_or("schedutil");
    let min_f = first.map(|c| c.min_freq_khz).unwrap_or(300_000);
    let max_f = first.map(|c| c.max_freq_khz).unwrap_or(1_804_800);

    format!(
        "# Généré par cpupower-mobile (Arch Linux ARM / Plasma Mobile)\n\
         governor='{gov}'\n\
         min_freq='{min_f}kHz'\n\
         max_freq='{max_f}kHz'\n"
    )
}
