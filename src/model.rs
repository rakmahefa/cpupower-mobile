use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Onglets principaux de la barre de navigation inférieure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Profiles,
    Clusters,
    Idle,
    Settings,
}

/// Informations dynamiques sur un cluster / domaine cpufreq.
#[derive(Debug, Clone)]
pub struct ClusterInfo {
    /// Identifiant du premier cœur représentant le cluster (ex: 0, 4, 7).
    pub id: usize,
    /// Liste des cœurs du cluster au format cpulist (ex: "0-3", "4-6", "7").
    pub cpulist: String,
    /// Tous les numéros de cœurs membres du cluster.
    pub cpus: Vec<usize>,
    /// Nom lisible (ex: "Cluster 0 (CPU 0-3)").
    pub label: String,
    /// Nom du pilote cpufreq (ex: "qcom-cpufreq-hw").
    pub driver: String,
    /// Fréquence actuelle en kHz.
    pub cur_freq_khz: u64,
    /// Fréquence minimale configurée (policy) en kHz.
    pub min_freq_khz: u64,
    /// Fréquence maximale configurée (policy) en kHz.
    pub max_freq_khz: u64,
    /// Limite matérielle minimale en kHz.
    pub hw_min_khz: u64,
    /// Limite matérielle maximale en kHz.
    pub hw_max_khz: u64,
    /// Paliers de fréquence disponibles en kHz (triés croissants).
    pub available_freqs_khz: Vec<u64>,
    /// Governor actif.
    pub governor: String,
    /// Liste des governors disponibles.
    pub available_governors: Vec<String>,
}

impl ClusterInfo {
    /// Retourne la fréquence en MHz ou GHz lisible.
    pub fn format_freq(khz: u64) -> String {
        if khz >= 1_000_000 {
            format!("{:.2} GHz", khz as f64 / 1_000_000.0)
        } else {
            format!("{} MHz", khz / 1_000)
        }
    }

    /// Position relative (0.0..=1.0) de la fréquence actuelle dans la plage matérielle.
    pub fn cur_ratio(&self) -> f32 {
        if self.hw_max_khz <= self.hw_min_khz {
            return 0.0;
        }
        let clamped = self.cur_freq_khz.clamp(self.hw_min_khz, self.hw_max_khz);
        (clamped - self.hw_min_khz) as f32 / (self.hw_max_khz - self.hw_min_khz) as f32
    }

    /// Aligne une fréquence en kHz sur le palier matériel disponible le plus proche.
    pub fn snap_freq(&self, target_khz: u64) -> u64 {
        if self.available_freqs_khz.is_empty() {
            return target_khz.clamp(self.hw_min_khz, self.hw_max_khz);
        }
        *self
            .available_freqs_khz
            .iter()
            .min_by_key(|&&f| f.abs_diff(target_khz))
            .unwrap_or(&target_khz)
    }
}

/// Édition locale d'un cluster dans l'onglet Clusters & Fréquences.
#[derive(Debug, Clone)]
pub struct ClusterDraft {
    pub governor: String,
    pub min_freq_khz: u64,
    pub max_freq_khz: u64,
}

impl From<&ClusterInfo> for ClusterDraft {
    fn from(info: &ClusterInfo) -> Self {
        Self {
            governor: info.governor.clone(),
            min_freq_khz: info.min_freq_khz,
            max_freq_khz: info.max_freq_khz,
        }
    }
}

/// État de veille CPU (cpuidle) d'un cœur/cluster.
#[derive(Debug, Clone)]
pub struct IdleState {
    pub index: usize,
    pub name: String,
    pub description: String,
    pub latency_us: u64,
    pub disabled: bool,
    pub time_us: u64,
    pub usage: u64,
}

/// Résidence d'un état Idle obtenue via `cpupower monitor -m Idle_Stats`.
#[derive(Debug, Clone)]
pub struct IdleMonitorSample {
    pub cpu: usize,
    pub residencies: Vec<(String, f32)>,
}

/// Configuration d'un cluster enregistrée dans un profil.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterProfile {
    pub governor: String,
    pub min_freq_khz: u64,
    pub max_freq_khz: u64,
}

/// Profil d'alimentation (intégré ou personnalisé).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub builtin: bool,
    /// Règle par défaut (si un cluster spécifique n'est pas listé dans `clusters`).
    pub default_governor: String,
    /// Ratio (0..=100) appliqué aux limites matérielles pour les profils génériques.
    pub default_max_pct: Option<u8>,
    pub default_min_pct: Option<u8>,
    /// Réglages exacts par cpulist (ex: "0-3", "4-6", "7").
    #[serde(default)]
    pub clusters: BTreeMap<String, ClusterProfile>,
}

/// Préférences globales persistées localement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// Intervalle de rafraîchissement en secondes (0 = manuel uniquement).
    pub refresh_secs: f32,
    /// Mettre en pause les lectures quand la fenêtre n'a pas le focus.
    pub pause_when_unfocused: bool,
    /// Utiliser le backend simulé (utile sur PC pour tester sans cpupower).
    pub use_mock_backend: bool,
    /// Afficher la confirmation visuelle (aperçu commande) avant d'appliquer.
    pub show_command_preview: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            refresh_secs: 1.0,
            pause_when_unfocused: true,
            use_mock_backend: false,
            show_command_preview: true,
        }
    }
}

/// Entrée du journal des commandes et erreurs.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub command: String,
    pub ok: bool,
    pub message: String,
}

/// État système global affiché sur le tableau de bord.
#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    pub soc_temp_c: Option<f32>,
    pub cpu_usage_pct: Option<f32>,
    pub cpupower_service_enabled: Option<bool>,
}
