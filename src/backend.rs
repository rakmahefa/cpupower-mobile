use crate::model::{AppliedPolicy, ClusterInfo, IdleMonitorSample, IdleState};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

/// Interface abstraite pour piloter `cpupower` (réel via CLI/pkexec ou simulé).
///
/// `Send` est requis : le backend vit dans le thread de travail (voir `worker`),
/// jamais dans le thread d'interface.
pub trait CpuBackend: Send {
    fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String>;
    fn apply_cluster_policy(
        &self,
        cpulist: &str,
        governor: &str,
        min_khz: u64,
        max_khz: u64,
    ) -> Result<String, String>;

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String>;
    fn set_idle_state(
        &self,
        cpulist: &str,
        state_index: usize,
        enable: bool,
    ) -> Result<String, String>;
    fn sample_idle_monitor(&self) -> Result<Vec<IdleMonitorSample>, String>;

    /// Relit la politique réellement appliquée (utilisée pour vérifier une écriture).
    fn read_policy(&self, _cpulist: &str) -> Option<AppliedPolicy> {
        None
    }

    fn read_soc_temp_c(&self) -> Option<f32>;
    fn is_service_enabled(&self) -> Option<bool>;
    fn write_systemd_config(&self, content: &str, enable: bool) -> Result<String, String>;
}

/// Racine sysfs des politiques cpufreq.
const SYSFS_CPU: &str = "/sys/devices/system/cpu";

/// Backend réel utilisant `cpupower-7.4-1` avec `LC_ALL=C` et `pkexec` (Polkit).
pub struct CpucmdBackend;

impl CpucmdBackend {
    fn run_read(args: &[&str]) -> Result<String, String> {
        let out = Command::new("cpupower")
            .env("LC_ALL", "C")
            .args(args)
            .output()
            .map_err(|e| format!("Impossible de lancer cpupower: {e}"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Err(if !stderr.is_empty() { stderr } else { stdout });
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn run_pkexec(program: &str, args: &[&str]) -> Result<String, String> {
        let mut cmd_desc = format!("pkexec {program}");
        for a in args {
            cmd_desc.push(' ');
            cmd_desc.push_str(a);
        }

        let out = Command::new("pkexec")
            .env("LC_ALL", "C")
            .arg(program)
            .args(args)
            .output()
            .map_err(|e| format!("Impossible de lancer pkexec: {e}"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if stderr.is_empty() {
                format!(
                    "Échec (code {:?}) : autorisation refusée ou erreur cpupower.",
                    out.status.code()
                )
            } else {
                stderr
            };
            return Err(format!("{cmd_desc} -> {msg}"));
        }
        Ok(cmd_desc)
    }

    /// Parse un nombre suivi d'une unité (Hz, kHz, MHz, GHz) vers des kHz.
    fn parse_freq_to_khz(val_str: &str, unit: &str) -> Option<u64> {
        let normalized = val_str.replace(',', ".");
        let v: f64 = normalized.parse().ok()?;
        let mult = match unit.to_ascii_lowercase().as_str() {
            "hz" => 0.001,
            "khz" => 1.0,
            "mhz" => 1_000.0,
            "ghz" => 1_000_000.0,
            _ => return None,
        };
        Some((v * mult).round() as u64)
    }

    /// Extrait une paire (min_khz, max_khz) depuis "hardware limits: 300 MHz - 1.80 GHz".
    fn parse_freq_range(line: &str) -> Option<(u64, u64)> {
        let after_colon = line.split(':').nth(1)?;
        let mut parts = after_colon.split('-');
        let left = parts.next()?.trim();
        let right = parts.next()?.trim();

        let mut ltoks = left.split_whitespace();
        let lval = ltoks.next()?;
        let lunit = ltoks.next()?;

        let mut rtoks = right.split_whitespace();
        let rval = rtoks.next()?;
        let runit = rtoks.next()?;

        Some((
            Self::parse_freq_to_khz(lval, lunit)?,
            Self::parse_freq_to_khz(rval, runit)?,
        ))
    }

    /// Parse une liste de cœurs style "0 1 2 3" ou "0-3" vers Vec<usize>.
    fn parse_cpu_list(text: &str) -> Vec<usize> {
        let mut cpus = Vec::new();
        for token in text.split(|c: char| c.is_whitespace() || c == ',') {
            let t = token.trim();
            if t.is_empty() {
                continue;
            }
            if let Some((a, b)) = t.split_once('-') {
                if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    for i in start..=end {
                        if !cpus.contains(&i) {
                            cpus.push(i);
                        }
                    }
                }
            } else if let Ok(n) = t.parse::<usize>() {
                if !cpus.contains(&n) {
                    cpus.push(n);
                }
            }
        }
        cpus.sort_unstable();
        cpus
    }

    /// Formate une liste triée de CPUs en syntaxe cpulist compacte (ex: [0,1,2,3] -> "0-3").
    fn format_cpulist(cpus: &[usize]) -> String {
        if cpus.is_empty() {
            return "0".to_string();
        }
        let mut sorted = cpus.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        let mut ranges = Vec::new();
        let mut start = sorted[0];
        let mut prev = sorted[0];
        for &c in &sorted[1..] {
            if c == prev + 1 {
                prev = c;
            } else {
                if start == prev {
                    ranges.push(format!("{start}"));
                } else {
                    ranges.push(format!("{start}-{prev}"));
                }
                start = c;
                prev = c;
            }
        }
        if start == prev {
            ranges.push(format!("{start}"));
        } else {
            ranges.push(format!("{start}-{prev}"));
        }
        ranges.join(",")
    }

    /// Lit `scaling_available_frequencies` depuis sysfs en complément si `cpupower` n'affiche pas les paliers.
    fn read_sysfs_freqs(cpu: usize) -> Vec<u64> {
        Self::read_sysfs_freqs_from(Path::new(SYSFS_CPU), cpu)
    }

    fn read_sysfs_freqs_from(root: &Path, cpu: usize) -> Vec<u64> {
        let path = root.join(format!("cpu{cpu}/cpufreq/scaling_available_frequencies"));
        let Ok(content) = fs::read_to_string(path) else {
            return Vec::new();
        };
        let mut freqs: Vec<u64> = content
            .split_whitespace()
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        freqs.sort_unstable();
        freqs.dedup();
        freqs
    }

    /// Parse la sortie de `cpupower -c all frequency-info` et regroupe par cluster.
    ///
    /// Les CPU sans cpufreq (hors ligne, ou `no or unknown cpufreq driver is active`)
    /// sont ignorés : aucune valeur n'est inventée pour eux.
    pub fn parse_frequency_info(output: &str) -> Vec<ClusterInfo> {
        struct RawCpu {
            id: usize,
            driver: String,
            related: Vec<usize>,
            hw_min: u64,
            hw_max: u64,
            pol_min: u64,
            pol_max: u64,
            cur_khz: Option<u64>,
            governor: Option<String>,
            avail_govs: Vec<String>,
            avail_freqs: Vec<u64>,
            has_cpufreq: bool,
        }

        let mut raw_cpus: Vec<RawCpu> = Vec::new();
        let mut current: Option<RawCpu> = None;

        for line in output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("analyzing CPU ") {
                if let Some(prev) = current.take() {
                    raw_cpus.push(prev);
                }
                let id_str = rest.trim_end_matches(':').trim();
                let id = id_str.parse::<usize>().unwrap_or(0);
                current = Some(RawCpu {
                    id,
                    driver: String::new(),
                    related: vec![id],
                    hw_min: 0,
                    hw_max: 0,
                    pol_min: 0,
                    pol_max: 0,
                    cur_khz: None,
                    governor: None,
                    avail_govs: Vec::new(),
                    avail_freqs: Vec::new(),
                    has_cpufreq: false,
                });
                continue;
            }

            let Some(cpu) = current.as_mut() else {
                continue;
            };

            if let Some(val) = trimmed.strip_prefix("driver:") {
                let val = val.trim();
                if !val.is_empty() && !Self::is_not_available(val) {
                    cpu.driver = val.to_string();
                    cpu.has_cpufreq = true;
                }
            } else if trimmed.starts_with("CPUs which run at the same hardware frequency:")
                || trimmed
                    .starts_with("CPUs which need to have their frequency coordinated by software:")
            {
                if let Some(val) = trimmed.split(':').nth(1) {
                    let parsed = Self::parse_cpu_list(val);
                    if !parsed.is_empty() {
                        cpu.related = parsed;
                    }
                }
            } else if trimmed.starts_with("hardware limits:") {
                if let Some((mn, mx)) = Self::parse_freq_range(trimmed) {
                    cpu.hw_min = mn;
                    cpu.hw_max = mx;
                    cpu.has_cpufreq = true;
                }
            } else if trimmed.starts_with("available frequency steps:")
                || trimmed.starts_with("boost frequency steps:")
            {
                if let Some(val) = trimmed.split(':').nth(1) {
                    let mut freqs = Vec::new();
                    for chunk in val.split(',') {
                        let mut toks = chunk.split_whitespace();
                        if let (Some(v), Some(u)) = (toks.next(), toks.next()) {
                            if let Some(khz) = Self::parse_freq_to_khz(v, u) {
                                freqs.push(khz);
                            }
                        }
                    }
                    freqs.sort_unstable();
                    freqs.dedup();
                    if !freqs.is_empty() {
                        cpu.has_cpufreq = true;
                        if trimmed.starts_with("available") {
                            cpu.avail_freqs = freqs;
                        } else {
                            // `boost frequency steps` complète les paliers disponibles.
                            cpu.avail_freqs.extend(freqs);
                            cpu.avail_freqs.sort_unstable();
                            cpu.avail_freqs.dedup();
                        }
                    }
                }
            } else if trimmed.starts_with("available cpufreq governors:") {
                if let Some(val) = trimmed.split(':').nth(1) {
                    let govs = Self::parse_governor_list(val);
                    if !govs.is_empty() {
                        cpu.avail_govs = govs;
                        cpu.has_cpufreq = true;
                    }
                }
            } else if trimmed.starts_with("current policy: frequency should be within") {
                if let Some(rest) =
                    trimmed.strip_prefix("current policy: frequency should be within")
                {
                    let before_dot = rest.split('.').next().unwrap_or(rest);
                    let mut parts = before_dot.split(" and ");
                    if let (Some(l), Some(r)) = (parts.next(), parts.next()) {
                        let mut lt = l.split_whitespace();
                        let mut rt = r.split_whitespace();
                        if let (Some(lv), Some(lu), Some(rv), Some(ru)) =
                            (lt.next(), lt.next(), rt.next(), rt.next())
                        {
                            if let (Some(mn), Some(mx)) = (
                                Self::parse_freq_to_khz(lv, lu),
                                Self::parse_freq_to_khz(rv, ru),
                            ) {
                                cpu.pol_min = mn;
                                cpu.pol_max = mx;
                            }
                        }
                    }
                }
            } else if trimmed.starts_with("The governor \"") {
                if let Some(after_q) = trimmed.strip_prefix("The governor \"") {
                    if let Some(gov) = after_q.split('"').next() {
                        if !gov.trim().is_empty() {
                            cpu.governor = Some(gov.trim().to_string());
                        }
                    }
                }
            } else if trimmed.starts_with("current CPU frequency:") {
                if let Some(after_colon) = trimmed.split(':').nth(1) {
                    let mut toks = after_colon.split_whitespace();
                    if let (Some(v), Some(u)) = (toks.next(), toks.next()) {
                        // « Unable to call hardware/kernel » ne doit pas devenir une mesure.
                        cpu.cur_khz = Self::parse_freq_to_khz(v, u);
                    }
                }
            }
        }

        if let Some(prev) = current.take() {
            raw_cpus.push(prev);
        }

        // Déduplication par cluster (clé = cpulist normalisé)
        let mut by_cluster: BTreeMap<String, ClusterInfo> = BTreeMap::new();
        for rc in raw_cpus {
            if !rc.has_cpufreq {
                continue;
            }
            let cpulist = Self::format_cpulist(&rc.related);
            if by_cluster.contains_key(&cpulist) {
                continue;
            }
            let first_id = *rc.related.first().unwrap_or(&rc.id);
            let mut avail_freqs = rc.avail_freqs;
            if avail_freqs.is_empty() {
                avail_freqs = Self::read_sysfs_freqs(first_id);
            }
            let Some(hw_min) = (if rc.hw_min > 0 {
                Some(rc.hw_min)
            } else {
                avail_freqs.first().copied()
            }) else {
                continue;
            };
            let hw_max = if rc.hw_max > 0 {
                rc.hw_max
            } else {
                avail_freqs.last().copied().unwrap_or(hw_min)
            };
            let pol_min = if rc.pol_min > 0 { rc.pol_min } else { hw_min };
            let pol_max = if rc.pol_max > 0 { rc.pol_max } else { hw_max };
            let avail_govs = match (rc.avail_govs.is_empty(), &rc.governor) {
                (false, _) => rc.avail_govs,
                (true, Some(gov)) => vec![gov.clone()],
                (true, None) => Vec::new(),
            };

            by_cluster.insert(
                cpulist.clone(),
                ClusterInfo {
                    id: first_id,
                    cpulist,
                    cpus: rc.related,
                    label: String::new(),
                    driver: if rc.driver.is_empty() {
                        "unknown".to_string()
                    } else {
                        rc.driver
                    },
                    cur_freq_khz: rc.cur_khz,
                    min_freq_khz: pol_min,
                    max_freq_khz: pol_max,
                    hw_min_khz: hw_min,
                    hw_max_khz: hw_max,
                    available_freqs_khz: avail_freqs,
                    governor: rc.governor.unwrap_or_else(|| "schedutil".to_string()),
                    available_governors: avail_govs,
                },
            );
        }

        let mut clusters: Vec<ClusterInfo> = by_cluster.into_values().collect();
        clusters.sort_by_key(|c| c.id);
        Self::assign_cluster_labels(&mut clusters);
        clusters
    }

    /// `cpupower` écrit `Not Available` quand cpufreq n'expose pas la donnée.
    fn is_not_available(val: &str) -> bool {
        val.trim().eq_ignore_ascii_case("not available")
    }

    /// Filtre les governors plausibles (`Not Available`, `unknown`… sont écartés).
    fn parse_governor_list(val: &str) -> Vec<String> {
        if Self::is_not_available(val) {
            return Vec::new();
        }
        val.split_whitespace()
            .filter(|g| {
                !g.is_empty()
                    && !Self::is_not_available(g)
                    && g.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
                    })
            })
            .map(|g| g.to_string())
            .collect()
    }

    /// Étiquette chaque cluster d'après sa plage matérielle réelle (pas d'après le
    /// nombre de cœurs, qui ne veut rien dire sur une topologie inconnue).
    fn assign_cluster_labels(clusters: &mut [ClusterInfo]) {
        if clusters.is_empty() {
            return;
        }
        let min_max = clusters.iter().map(|c| c.hw_max_khz).min().unwrap_or(0);
        let max_max = clusters.iter().map(|c| c.hw_max_khz).max().unwrap_or(0);
        let count = clusters.len();
        for (i, c) in clusters.iter_mut().enumerate() {
            let role = if count == 1 {
                "Cluster"
            } else if c.hw_max_khz == min_max {
                "Efficiency"
            } else if c.hw_max_khz == max_max {
                if c.cpus.len() == 1 {
                    "Prime"
                } else {
                    "Performance"
                }
            } else {
                "Performance"
            };
            c.label = format!("Cluster {i} — {role} (CPU {})", c.cpulist);
        }
    }

    /// Parse la sortie de `cpupower -c <cpu> idle-info`.
    ///
    /// Format réel (voir `tools/power/cpupower/utils/cpuidle-info.c`) : chaque état
    /// commence par une ligne `nom:` ou `nom (DISABLED) :`, sans index explicite ;
    /// l'index est l'ordre d'apparition.
    pub fn parse_idle_info(output: &str) -> Vec<IdleState> {
        let mut states = Vec::new();
        let mut current: Option<IdleState> = None;

        for line in output.lines() {
            let trimmed = line.trim();
            if let Some((index, name, disabled)) = Self::parse_idle_state_header(trimmed) {
                if let Some(prev) = current.take() {
                    states.push(prev);
                }
                current = Some(IdleState {
                    index: index.unwrap_or(states.len()),
                    name,
                    description: String::new(),
                    latency_us: 0,
                    disabled,
                    time_us: 0,
                    usage: 0,
                });
                continue;
            }

            let Some(st) = current.as_mut() else {
                continue;
            };

            if let Some(val) = trimmed.strip_prefix("Flags/Description:") {
                st.description = val.trim().to_string();
            } else if let Some(val) = trimmed.strip_prefix("Latency:") {
                st.latency_us = val.trim().parse::<u64>().unwrap_or(0);
            } else if let Some(val) = trimmed.strip_prefix("Usage:") {
                st.usage = val.trim().parse::<u64>().unwrap_or(0);
            } else if let Some(val) = trimmed.strip_prefix("Duration:") {
                st.time_us = val.trim().parse::<u64>().unwrap_or(0);
            } else if let Some(val) = trimmed.strip_prefix("Disabled:") {
                // Certaines versions ajoutent cette ligne ; le marqueur du nom prime.
                st.disabled = matches!(val.trim(), "1" | "true" | "yes");
            }
        }
        if let Some(prev) = current.take() {
            states.push(prev);
        }
        states
    }

    /// Reconnaît une ligne d'en-tête d'état idle.
    ///
    /// Retourne `(index explicite éventuel, nom, désactivé)`.
    fn parse_idle_state_header(line: &str) -> Option<(Option<usize>, String, bool)> {
        // Variante « state<N>: nom » (sans deux-points final).
        if let Some(rest) = line.strip_prefix("state") {
            if let Some((idx, name)) = rest.split_once(':') {
                if let Ok(index) = idx.trim().parse::<usize>() {
                    let (name, disabled) = Self::strip_disabled_marker(name);
                    if !name.is_empty() {
                        return Some((Some(index), name, disabled));
                    }
                }
            }
        }

        let rest = line.strip_suffix(':')?.trim_end();
        let (name_part, disabled) = Self::strip_disabled_marker(rest);
        if name_part.is_empty() {
            return None;
        }
        // Les autres lignes de `idle-info` finissent aussi par « : ».
        const KNOWN_LABELS: [&str; 6] = [
            "flags/description",
            "latency",
            "usage",
            "duration",
            "disabled",
            "number of idle states",
        ];
        let lowered = name_part.to_ascii_lowercase();
        if KNOWN_LABELS.contains(&lowered.as_str())
            || lowered.starts_with("available idle states")
            || lowered.starts_with("cpuidle")
            || lowered.starts_with("analyzing cpu")
        {
            return None;
        }
        Some((None, name_part, disabled))
    }

    /// Retire le marqueur `(DISABLED)` et retourne `(nom, désactivé)`.
    fn strip_disabled_marker(text: &str) -> (String, bool) {
        let trimmed = text.trim();
        for marker in ["(DISABLED)", "(disabled)"] {
            if let Some(before) = trimmed.strip_suffix(marker) {
                return (before.trim().to_string(), true);
            }
        }
        (trimmed.to_string(), false)
    }

    /// Parse la sortie tabulaire de `cpupower monitor -m Idle_Stats`.
    pub fn parse_idle_monitor(output: &str) -> Vec<IdleMonitorSample> {
        let mut samples = Vec::new();
        let mut headers: Vec<String> = Vec::new();

        for line in output.lines() {
            let trimmed = line.trim();
            if !trimmed.contains('|') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split('|').map(|s| s.trim()).collect();
            if cols.len() < 2 {
                continue;
            }
            if cols[0].eq_ignore_ascii_case("CPU") || cols[0].eq_ignore_ascii_case("PKG") {
                headers = cols.iter().map(|s| s.to_string()).collect();
                continue;
            }
            if headers.is_empty() {
                continue;
            }
            let cpu_col = if headers[0].eq_ignore_ascii_case("CPU") {
                cols[0]
            } else if headers
                .get(1)
                .map(|h| h.eq_ignore_ascii_case("CPU"))
                .unwrap_or(false)
            {
                cols[1]
            } else {
                continue;
            };
            let Ok(cpu) = cpu_col.parse::<usize>() else {
                continue;
            };
            let mut residencies = Vec::new();
            for (idx, val_str) in cols.iter().enumerate() {
                let h = headers.get(idx).map(|s| s.as_str()).unwrap_or("");
                if h.eq_ignore_ascii_case("CPU")
                    || h.eq_ignore_ascii_case("PKG")
                    || h.eq_ignore_ascii_case("CORE")
                    || h.is_empty()
                {
                    continue;
                }
                if let Ok(pct) = val_str.replace(',', ".").parse::<f32>() {
                    residencies.push((h.to_string(), pct));
                }
            }
            if !residencies.is_empty() {
                samples.push(IdleMonitorSample { cpu, residencies });
            }
        }
        samples
    }
}

impl CpuBackend for CpucmdBackend {
    fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String> {
        let out = Self::run_read(&["-c", "all", "frequency-info"])?;
        let mut clusters = Self::parse_frequency_info(&out);
        // `frequency-info` arrondit l'affichage (« 1.20 GHz ») ; sysfs donne les kHz
        // exacts, sans quoi l'écriture est arrondie par le noyau et la valeur « revient ».
        Self::enrich_from_sysfs(&mut clusters, Path::new(SYSFS_CPU));
        if clusters.is_empty() {
            return Err("Aucun cluster cpufreq détecté dans la sortie de cpupower.".to_string());
        }
        Ok(clusters)
    }

    fn apply_cluster_policy(
        &self,
        cpulist: &str,
        governor: &str,
        min_khz: u64,
        max_khz: u64,
    ) -> Result<String, String> {
        if min_khz > max_khz {
            return Err(
                "La fréquence min doit être inférieure ou égale à la fréquence max.".to_string(),
            );
        }
        let args = Self::frequency_set_args(cpulist, governor, min_khz, max_khz);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        Self::run_pkexec("cpupower", &refs)
    }

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String> {
        let cpu_s = cpu.to_string();
        let out = Self::run_read(&["-c", &cpu_s, "idle-info"])?;
        Ok(Self::parse_idle_info(&out))
    }

    fn set_idle_state(
        &self,
        cpulist: &str,
        state_index: usize,
        enable: bool,
    ) -> Result<String, String> {
        let flag = if enable { "-e" } else { "-d" };
        let idx_s = state_index.to_string();
        Self::run_pkexec("cpupower", &["-c", cpulist, "idle-set", flag, &idx_s])
    }

    fn sample_idle_monitor(&self) -> Result<Vec<IdleMonitorSample>, String> {
        // Mesure rapide de 0.5 s via `sleep 0.5` pour ne pas bloquer longtemps
        let out = Self::run_read(&["monitor", "-m", "Idle_Stats", "sleep", "0.5"])?;
        Ok(Self::parse_idle_monitor(&out))
    }

    fn read_policy(&self, cpulist: &str) -> Option<AppliedPolicy> {
        Self::read_policy_from(Path::new(SYSFS_CPU), cpulist)
    }

    fn read_soc_temp_c(&self) -> Option<f32> {
        Self::soc_temp_from(Path::new("/sys/class/thermal"))
    }

    fn is_service_enabled(&self) -> Option<bool> {
        let out = Command::new("systemctl")
            .args(["is-enabled", "cpupower.service"])
            .output()
            .ok()?;
        Self::service_state_from(&String::from_utf8_lossy(&out.stdout))
    }

    fn write_systemd_config(&self, content: &str, enable: bool) -> Result<String, String> {
        self.write_conf(content, enable)
    }
}

impl CpucmdBackend {
    /// Relit `scaling_*` du premier CPU du cluster (chemin sysfs injectable en test).
    fn read_policy_from(root: &Path, cpulist: &str) -> Option<AppliedPolicy> {
        let cpu = Self::parse_cpu_list(cpulist).first().copied()?;
        let base = root.join(format!("cpu{cpu}/cpufreq"));
        Some(AppliedPolicy {
            governor: Self::read_sysfs_string(&base.join("scaling_governor"))?,
            min_freq_khz: Self::read_sysfs_u64(&base.join("scaling_min_freq"))?,
            max_freq_khz: Self::read_sysfs_u64(&base.join("scaling_max_freq"))?,
        })
    }
}

impl CpucmdBackend {
    /// Arguments de `cpupower frequency-set` (séparés pour être testables).
    fn frequency_set_args(
        cpulist: &str,
        governor: &str,
        min_khz: u64,
        max_khz: u64,
    ) -> Vec<String> {
        vec![
            "-c".to_string(),
            cpulist.to_string(),
            "frequency-set".to_string(),
            "-g".to_string(),
            governor.to_string(),
            "-d".to_string(),
            format!("{min_khz}kHz"),
            "-u".to_string(),
            format!("{max_khz}kHz"),
        ]
    }

    /// Installe la configuration cpupower puis active/désactive le service.
    fn write_conf(&self, content: &str, enable: bool) -> Result<String, String> {
        // NamedTempFile uses exclusive creation and restrictive permissions. Avoid a
        // predictable /tmp pathname (and never interpolate paths into a root shell).
        let mut temporary = tempfile::Builder::new()
            .prefix("cpupower-mobile-")
            .suffix(".conf")
            .tempfile()
            .map_err(|e| format!("Création du fichier temporaire sécurisée impossible : {e}"))?;
        temporary
            .write_all(content.as_bytes())
            .map_err(|e| format!("Écriture de la configuration temporaire impossible : {e}"))?;
        temporary.flush().map_err(|e| {
            format!("Synchronisation de la configuration temporaire impossible : {e}")
        })?;

        let tmp_path = temporary
            .path()
            .to_str()
            .ok_or_else(|| "Chemin temporaire non UTF-8 inattendu.".to_string())?;

        let install_result = Self::run_pkexec(
            "install",
            &["-m", "0644", tmp_path, "/etc/default/cpupower-service.conf"],
        );
        // Ensure the temporary file is removed before returning, including on errors.
        drop(temporary);
        install_result?;

        let systemctl_args: &[&str] = if enable {
            &["enable", "--now", "cpupower.service"]
        } else {
            &["disable", "cpupower.service"]
        };
        let systemctl_result = Self::run_pkexec("systemctl", systemctl_args)?;
        Ok(format!(
            "install cpupower-service.conf && {systemctl_result}"
        ))
    }

    fn read_sysfs_u64(path: &Path) -> Option<u64> {
        fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    fn read_sysfs_string(path: &Path) -> Option<String> {
        let value = fs::read_to_string(path).ok()?.trim().to_string();
        (!value.is_empty()).then_some(value)
    }

    /// Remplace les valeurs déduites du texte de `cpupower frequency-info` par les
    /// valeurs exactes de sysfs.
    ///
    /// `frequency-info` affiche les fréquences arrondies (« 1.20 GHz »), ce qui donne
    /// 1 200 000 kHz là où l'OPP du noyau vaut 1 190 400 kHz : l'écriture était alors
    /// arrondie par le noyau et le curseur revenait sur une autre valeur. Les fichiers
    /// sysfs donnent les kHz exacts.
    pub fn enrich_from_sysfs(clusters: &mut [ClusterInfo], root: &Path) {
        for cluster in clusters.iter_mut() {
            let base = root.join(format!("cpu{}/cpufreq", cluster.id));
            if let Some(min) = Self::read_sysfs_u64(&base.join("cpuinfo_min_freq")) {
                cluster.hw_min_khz = min;
            }
            if let Some(max) = Self::read_sysfs_u64(&base.join("cpuinfo_max_freq")) {
                cluster.hw_max_khz = max;
            }
            if let Some(min) = Self::read_sysfs_u64(&base.join("scaling_min_freq")) {
                cluster.min_freq_khz = min;
            }
            if let Some(max) = Self::read_sysfs_u64(&base.join("scaling_max_freq")) {
                cluster.max_freq_khz = max;
            }
            if let Some(gov) = Self::read_sysfs_string(&base.join("scaling_governor")) {
                cluster.governor = gov;
            }
            let steps = Self::read_sysfs_freqs_from(root, cluster.id);
            if !steps.is_empty() {
                cluster.available_freqs_khz = steps;
            }
            if cluster.hw_max_khz < cluster.hw_min_khz {
                cluster.hw_max_khz = cluster.hw_min_khz;
            }
        }
    }

    fn soc_temp_from(root: &Path) -> Option<f32> {
        let entries = fs::read_dir(root).ok()?;
        let mut max_temp: Option<f32> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if !name_s.starts_with("thermal_zone") {
                continue;
            }
            let ztype = fs::read_to_string(entry.path().join("type"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Seules les zones CPU sont retenues : une zone GPU/batterie/`xo-therm`
            // n'est pas la température du SoC et ne doit jamais être affichée comme telle.
            let is_cpu = ztype.contains("cpu")
                || ztype.contains("cpuss")
                || ztype.contains("kryo")
                || ztype.contains("cluster");
            if !is_cpu {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(entry.path().join("temp")) {
                if let Ok(value) = raw.trim().parse::<f32>() {
                    // Certains pilotes exposent des millidegrés, d'autres des degrés.
                    let c = if value > 200.0 { value / 1000.0 } else { value };
                    if (0.0..=130.0).contains(&c) {
                        max_temp = Some(max_temp.map_or(c, |prev: f32| prev.max(c)));
                    }
                }
            }
        }
        max_temp
    }

    /// `systemctl is-enabled` sort aussi `not-found`, `masked`, `static`, `alias`…
    /// Seuls `enabled`/`disabled` répondent à la question posée.
    fn service_state_from(stdout: &str) -> Option<bool> {
        match stdout.trim().to_ascii_lowercase().as_str() {
            "enabled" | "enabled-runtime" => Some(true),
            "disabled" | "disabled-runtime" => Some(false),
            _ => None,
        }
    }
}

/// Lecteur léger de charge CPU globale via `/proc/stat`.
#[derive(Default)]
pub struct CpuLoadReader {
    prev_total: u64,
    prev_idle: u64,
}

impl CpuLoadReader {
    pub fn sample(&mut self) -> Option<f32> {
        let content = fs::read_to_string("/proc/stat").ok()?;
        let line = content.lines().next()?;
        Self::sample_line(self, line)
    }

    /// Calcule la charge à partir de la première ligne de `/proc/stat`.
    fn sample_line(&mut self, line: &str) -> Option<f32> {
        let fields: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if fields.len() < 4 {
            return None;
        }
        // `guest`/`guest_nice` sont déjà comptés dans `user`/`nice` : les inclure
        // gonflerait le total et surestimerait la charge.
        let counted = &fields[..fields.len().min(8)];
        let total: u64 = counted.iter().sum();
        let idle: u64 = counted[3] + counted.get(4).copied().unwrap_or(0);

        if self.prev_total == 0 {
            self.prev_total = total;
            self.prev_idle = idle;
            return None;
        }
        let dt = total.saturating_sub(self.prev_total);
        let di = idle.saturating_sub(self.prev_idle);
        self.prev_total = total;
        self.prev_idle = idle;
        if dt == 0 {
            return None;
        }
        Some(((dt.saturating_sub(di)) as f32 / dt as f32) * 100.0)
    }
}

/// État simulé : clusters, états idle par CPU et état du service cpupower.
type MockState = (Vec<ClusterInfo>, BTreeMap<usize, Vec<IdleState>>, bool);

/// Backend simulé (reproduit la topologie tri-cluster Snapdragon 865 / OnePlus 8).
///
/// L'état vit dans le backend : il doit être créé une seule fois et réutilisé,
/// sinon les réglages simulés sont perdus à chaque lecture.
pub struct MockBackend {
    state: std::cell::RefCell<MockState>,
}

impl MockBackend {
    pub fn new() -> Self {
        let clusters = vec![
            ClusterInfo {
                id: 0,
                cpulist: "0-3".to_string(),
                cpus: vec![0, 1, 2, 3],
                label: "Cluster 0 — Efficiency (CPU 0-3)".to_string(),
                driver: "qcom-cpufreq-hw (mock)".to_string(),
                cur_freq_khz: Some(1_075_200),
                min_freq_khz: 300_000,
                max_freq_khz: 1_804_800,
                hw_min_khz: 300_000,
                hw_max_khz: 1_804_800,
                available_freqs_khz: vec![
                    300_000, 403_200, 576_000, 787_200, 960_000, 1_075_200, 1_248_000, 1_420_800,
                    1_593_600, 1_804_800,
                ],
                governor: "schedutil".to_string(),
                available_governors: vec![
                    "powersave".to_string(),
                    "schedutil".to_string(),
                    "ondemand".to_string(),
                    "performance".to_string(),
                ],
            },
            ClusterInfo {
                id: 4,
                cpulist: "4-6".to_string(),
                cpus: vec![4, 5, 6],
                label: "Cluster 1 — Performance (CPU 4-6)".to_string(),
                driver: "qcom-cpufreq-hw (mock)".to_string(),
                cur_freq_khz: Some(1_478_400),
                min_freq_khz: 710_400,
                max_freq_khz: 2_419_200,
                hw_min_khz: 710_400,
                hw_max_khz: 2_419_200,
                available_freqs_khz: vec![
                    710_400, 940_800, 1_171_200, 1_363_200, 1_478_400, 1_670_400, 1_862_400,
                    2_054_400, 2_246_400, 2_419_200,
                ],
                governor: "schedutil".to_string(),
                available_governors: vec![
                    "powersave".to_string(),
                    "schedutil".to_string(),
                    "ondemand".to_string(),
                    "performance".to_string(),
                ],
            },
            ClusterInfo {
                id: 7,
                cpulist: "7".to_string(),
                cpus: vec![7],
                label: "Cluster 2 — Prime (CPU 7)".to_string(),
                driver: "qcom-cpufreq-hw (mock)".to_string(),
                cur_freq_khz: Some(1_075_200),
                min_freq_khz: 844_800,
                max_freq_khz: 2_841_600,
                hw_min_khz: 844_800,
                hw_max_khz: 2_841_600,
                available_freqs_khz: vec![
                    844_800, 1_075_200, 1_305_600, 1_555_200, 1_804_800, 2_054_400, 2_284_800,
                    2_553_600, 2_841_600,
                ],
                governor: "schedutil".to_string(),
                available_governors: vec![
                    "powersave".to_string(),
                    "schedutil".to_string(),
                    "ondemand".to_string(),
                    "performance".to_string(),
                ],
            },
        ];

        let mut idle = BTreeMap::new();
        for c in &clusters {
            idle.insert(
                c.id,
                vec![
                    IdleState {
                        index: 0,
                        name: "WFI".to_string(),
                        description: "ARM WFI".to_string(),
                        latency_us: 1,
                        disabled: false,
                        time_us: 1_420_000,
                        usage: 4520,
                    },
                    IdleState {
                        index: 1,
                        name: "cpu-sleep-0-0".to_string(),
                        description: "psci_idle deep sleep".to_string(),
                        latency_us: 640,
                        disabled: false,
                        time_us: 8_910_000,
                        usage: 980,
                    },
                ],
            );
        }

        Self {
            state: std::cell::RefCell::new((clusters, idle, false)),
        }
    }
}

impl CpuBackend for MockBackend {
    fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String> {
        Ok(self.state.borrow().0.clone())
    }

    fn read_policy(&self, cpulist: &str) -> Option<AppliedPolicy> {
        let state = self.state.borrow();
        state
            .0
            .iter()
            .find(|c| c.cpulist == cpulist)
            .map(|c| AppliedPolicy {
                governor: c.governor.clone(),
                min_freq_khz: c.min_freq_khz,
                max_freq_khz: c.max_freq_khz,
            })
    }

    fn apply_cluster_policy(
        &self,
        cpulist: &str,
        governor: &str,
        min_khz: u64,
        max_khz: u64,
    ) -> Result<String, String> {
        if min_khz > max_khz {
            return Err("min > max interdit.".to_string());
        }
        let mut st = self.state.borrow_mut();
        for c in &mut st.0 {
            if c.cpulist == cpulist {
                c.governor = governor.to_string();
                c.min_freq_khz = min_khz;
                c.max_freq_khz = max_khz;
                c.cur_freq_khz = Some(c.cur_freq_khz.unwrap_or(min_khz).clamp(min_khz, max_khz));
            }
        }
        Ok(format!(
            "[MOCK] pkexec cpupower -c {cpulist} frequency-set -g {governor} -d {min_khz}kHz -u {max_khz}kHz"
        ))
    }

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String> {
        Ok(self.state.borrow().1.get(&cpu).cloned().unwrap_or_default())
    }

    fn set_idle_state(
        &self,
        cpulist: &str,
        state_index: usize,
        enable: bool,
    ) -> Result<String, String> {
        let mut st = self.state.borrow_mut();
        let clusters = st.0.clone();
        for c in clusters {
            if c.cpulist == cpulist {
                if let Some(list) = st.1.get_mut(&c.id) {
                    if let Some(s) = list.iter_mut().find(|s| s.index == state_index) {
                        s.disabled = !enable;
                    }
                }
            }
        }
        let flag = if enable { "-e" } else { "-d" };
        Ok(format!(
            "[MOCK] pkexec cpupower -c {cpulist} idle-set {flag} {state_index}"
        ))
    }

    fn sample_idle_monitor(&self) -> Result<Vec<IdleMonitorSample>, String> {
        Ok(vec![
            IdleMonitorSample {
                cpu: 0,
                residencies: vec![("WFI".to_string(), 18.4), ("cpu-".to_string(), 62.1)],
            },
            IdleMonitorSample {
                cpu: 4,
                residencies: vec![("WFI".to_string(), 11.2), ("cpu-".to_string(), 78.6)],
            },
            IdleMonitorSample {
                cpu: 7,
                residencies: vec![("WFI".to_string(), 6.5), ("cpu-".to_string(), 89.2)],
            },
        ])
    }

    fn read_soc_temp_c(&self) -> Option<f32> {
        Some(38.4)
    }

    fn is_service_enabled(&self) -> Option<bool> {
        Some(self.state.borrow().2)
    }

    fn write_systemd_config(&self, _content: &str, enable: bool) -> Result<String, String> {
        self.state.borrow_mut().2 = enable;
        Ok(format!(
            "[MOCK] /etc/default/cpupower-service.conf écrit, service enabled={enable}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sortie réelle de `cpupower -c all frequency-info` sur OnePlus 8 (SM8250).
    const SM8250_FREQ_INFO: &str = "\
analyzing CPU 0:
  driver: qcom-cpufreq-hw
  CPUs which run at the same hardware frequency: 0 1 2 3
  CPUs which need to have their frequency coordinated by software: 0 1 2 3
  maximum transition latency:  Cannot determine or is not supported.
  hardware limits: 300000 kHz - 1.80 GHz
  available frequency steps:  300 MHz, 403 MHz, 518 MHz, 614 MHz, 787 MHz, 864 MHz, 1.02 GHz, 1.08 GHz, 1.20 GHz, 1.32 GHz, 1.44 GHz, 1.51 GHz, 1.61 GHz, 1.71 GHz, 1.80 GHz
  available cpufreq governors: conservative ondemand userspace powersave performance schedutil
  current policy: frequency should be within 300 MHz and 1.80 GHz.
                  The governor \"schedutil\" may decide which speed to use
                  within this range.
  current CPU frequency: 1.02 GHz (asserted by call to hardware)
  boost state support:
    Supported: no
    Active: no
analyzing CPU 4:
  driver: qcom-cpufreq-hw
  CPUs which run at the same hardware frequency: 4 5 6
  CPUs which need to have their frequency coordinated by software: 4 5 6
  hardware limits: 710 MHz - 2.42 GHz
  available frequency steps:  710 MHz, 864 MHz, 1.02 GHz, 1.20 GHz, 1.44 GHz, 1.67 GHz, 1.80 GHz, 2.02 GHz, 2.21 GHz, 2.42 GHz
  available cpufreq governors: conservative ondemand userspace powersave performance schedutil
  current policy: frequency should be within 710 MHz and 2.42 GHz.
                  The governor \"schedutil\" may decide which speed to use
                  within this range.
  current CPU frequency: Unable to call hardware
  current CPU frequency: 1.44 GHz (asserted by call to kernel)
analyzing CPU 7:
  driver: qcom-cpufreq-hw
  CPUs which run at the same hardware frequency: 7
  CPUs which need to have their frequency coordinated by software: 7
  hardware limits: 844 MHz - 2.84 GHz
  available frequency steps:  844 MHz, 1.06 GHz, 1.32 GHz, 1.55 GHz, 1.80 GHz, 2.11 GHz, 2.42 GHz, 2.65 GHz, 2.84 GHz
  available cpufreq governors: conservative ondemand userspace powersave performance schedutil
  current policy: frequency should be within 844 MHz and 2.84 GHz.
                  The governor \"performance\" may decide which speed to use
                  within this range.
  current CPU frequency: 1.80 GHz (asserted by call to hardware)
  boost state support:
    Supported: no
    Active: no
";

    /// Sortie réelle de `cpupower -c 0 idle-info` (noyau 6.8, cpupower 7.4).
    const REAL_IDLE_INFO: &str = "\
CPUidle driver: psci_idle
CPUidle governor: menu
analyzing CPU 0:

Number of idle states: 2
Available idle states: WFI cpu-sleep-0-0
WFI:
Flags/Description: ARM WFI
Latency: 0
Usage: 4210
Duration: 0
cpu-sleep-0-0 (DISABLED) :
Flags/Description: psci_idle deep sleep
Latency: 640
Usage: 12
Duration: 345000
";

    #[test]
    fn idle_info_parses_real_cpupower_output() {
        let states = CpucmdBackend::parse_idle_info(REAL_IDLE_INFO);
        assert_eq!(states.len(), 2, "les 2 états réels doivent être lus");
        assert_eq!(states[0].index, 0);
        assert_eq!(states[0].name, "WFI");
        assert_eq!(states[0].description, "ARM WFI");
        assert_eq!(states[0].usage, 4210);
        assert!(!states[0].disabled);
        assert_eq!(states[1].index, 1);
        assert_eq!(states[1].name, "cpu-sleep-0-0");
        assert!(states[1].disabled, "marqueur (DISABLED) non détecté");
        assert_eq!(states[1].latency_us, 640);
        assert_eq!(states[1].time_us, 345000);
    }

    #[test]
    fn idle_info_ignores_header_lines() {
        let states = CpucmdBackend::parse_idle_info(REAL_IDLE_INFO);
        let names: Vec<&str> = states.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["WFI", "cpu-sleep-0-0"]);
    }

    #[test]
    fn idle_info_empty_when_cpuidle_absent() {
        let output = "CPUidle driver: none\nCPUidle governor: menu\nanalyzing CPU 0:\n\nCPU 0: No idle states\n\n";
        assert!(CpucmdBackend::parse_idle_info(output).is_empty());
    }

    #[test]
    fn frequency_info_splits_tri_cluster() {
        let clusters = CpucmdBackend::parse_frequency_info(SM8250_FREQ_INFO);
        assert_eq!(clusters.len(), 3);
        assert_eq!(clusters[0].cpulist, "0-3");
        assert_eq!(clusters[1].cpulist, "4-6");
        assert_eq!(clusters[2].cpulist, "7");
        assert_eq!(clusters[0].hw_min_khz, 300_000);
        assert_eq!(clusters[0].hw_max_khz, 1_800_000);
        assert_eq!(clusters[2].hw_max_khz, 2_840_000);
        assert_eq!(clusters[0].available_freqs_khz.len(), 15);
        assert_eq!(clusters[0].governor, "schedutil");
        assert_eq!(clusters[2].governor, "performance");
        assert!(clusters[0]
            .available_governors
            .contains(&"powersave".to_string()));
        assert_eq!(clusters[0].label, "Cluster 0 — Efficiency (CPU 0-3)");
        assert_eq!(clusters[2].label, "Cluster 2 — Prime (CPU 7)");
    }

    #[test]
    fn frequency_info_never_invents_a_current_frequency() {
        let clusters = CpucmdBackend::parse_frequency_info(SM8250_FREQ_INFO);
        // Cluster 4-6 : « Unable to call hardware » puis une lecture kernel valide.
        assert_eq!(clusters[1].cur_freq_khz, Some(1_440_000));

        let only_hardware_failure = SM8250_FREQ_INFO.replace(
            "  current CPU frequency: 1.44 GHz (asserted by call to kernel)\n",
            "",
        );
        let clusters = CpucmdBackend::parse_frequency_info(&only_hardware_failure);
        assert_eq!(
            clusters[1].cur_freq_khz, None,
            "une lecture matérielle impossible ne doit pas devenir la fréquence min"
        );
        assert_eq!(clusters[1].format_cur_freq(), "N/D");
    }

    /// Arborescence sysfs d'un OnePlus 8 (cluster 0-3) : OPP exacts du noyau.
    fn write_phone_sysfs(root: &Path, cpu: usize, freqs: &[u64], min: u64, max: u64) {
        let base = root.join(format!("cpu{cpu}/cpufreq"));
        fs::create_dir_all(&base).expect("cpufreq dir");
        fs::write(base.join("cpuinfo_min_freq"), format!("{min}\n")).expect("write");
        fs::write(base.join("cpuinfo_max_freq"), format!("{max}\n")).expect("write");
        fs::write(base.join("scaling_min_freq"), "300000\n").expect("write");
        fs::write(base.join("scaling_max_freq"), format!("{max}\n")).expect("write");
        fs::write(base.join("scaling_governor"), "schedutil\n").expect("write");
        let list: Vec<String> = freqs.iter().map(|f| f.to_string()).collect();
        fs::write(
            base.join("scaling_available_frequencies"),
            format!("{}\n", list.join(" ")),
        )
        .expect("write");
    }

    #[test]
    fn displayed_ghz_steps_are_rounded_and_must_be_replaced_by_sysfs() {
        // Ce que l'app déduisait de « available frequency steps: … 1.20 GHz … ».
        let mut clusters = CpucmdBackend::parse_frequency_info(SM8250_FREQ_INFO);
        let rounded: Vec<u64> = clusters[0]
            .available_freqs_khz
            .iter()
            .copied()
            .filter(|f| *f > 1_000_000)
            .collect();
        assert!(
            rounded.contains(&1_200_000),
            "la sortie cpupower est arrondie : {rounded:?}"
        );
        assert!(
            !rounded.contains(&1_190_400),
            "l'OPP exact n'est pas visible dans le texte de cpupower"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        write_phone_sysfs(
            dir.path(),
            0,
            &[
                300_000, 403_200, 518_400, 614_400, 787_200, 864_000, 1_017_600, 1_075_200,
                1_190_400, 1_324_800, 1_440_000, 1_516_800, 1_612_800, 1_708_800, 1_804_800,
            ],
            300_000,
            1_804_800,
        );
        CpucmdBackend::enrich_from_sysfs(&mut clusters, dir.path());

        assert_eq!(clusters[0].available_freqs_khz[8], 1_190_400);
        assert!(
            !clusters[0].available_freqs_khz.contains(&1_200_000),
            "les paliers arrondis doivent disparaître : {:?}",
            clusters[0].available_freqs_khz
        );
        // 1,25 GHz demandé -> 1,19 GHz réel : c'est cet arrondi qui « remettait » le curseur.
        assert_eq!(clusters[0].snap_freq(1_250_000), 1_190_400);
        // Les limites exactes permettent enfin d'atteindre le vrai maximum.
        assert_eq!(clusters[0].hw_max_khz, 1_804_800);
        assert_eq!(clusters[0].snap_freq(1_800_000), 1_804_800);
    }

    #[test]
    fn apply_above_1ghz_targets_the_exact_kernel_step() {
        let mut clusters = CpucmdBackend::parse_frequency_info(SM8250_FREQ_INFO);
        // Avant correctif : le palier arrondi de cpupower était envoyé tel quel.
        let before = CpucmdBackend::frequency_set_args(
            &clusters[0].cpulist,
            "powersave",
            clusters[0].snap_freq(300_000),
            clusters[0].snap_freq(1_250_000),
        );
        assert_eq!(before[8], "1200000kHz");

        let dir = tempfile::tempdir().expect("tempdir");
        write_phone_sysfs(
            dir.path(),
            0,
            &[
                300_000, 403_200, 518_400, 614_400, 787_200, 864_000, 1_017_600, 1_075_200,
                1_190_400, 1_324_800, 1_440_000, 1_516_800, 1_612_800, 1_708_800, 1_804_800,
            ],
            300_000,
            1_804_800,
        );
        CpucmdBackend::enrich_from_sysfs(&mut clusters, dir.path());
        let after = CpucmdBackend::frequency_set_args(
            &clusters[0].cpulist,
            "powersave",
            clusters[0].snap_freq(300_000),
            clusters[0].snap_freq(1_250_000),
        );
        // Après correctif : l'OPP exact du noyau, donc aucune réécriture par le pilote.
        assert_eq!(
            after.join(" "),
            "-c 0-3 frequency-set -g powersave -d 300000kHz -u 1190400kHz"
        );
    }

    #[test]
    fn enrich_from_sysfs_keeps_parsed_values_when_files_are_absent() {
        let mut clusters = CpucmdBackend::parse_frequency_info(SM8250_FREQ_INFO);
        let before = clusters[0].clone();
        let dir = tempfile::tempdir().expect("tempdir");
        CpucmdBackend::enrich_from_sysfs(&mut clusters, dir.path());
        assert_eq!(clusters[0].hw_min_khz, before.hw_min_khz);
        assert_eq!(clusters[0].hw_max_khz, before.hw_max_khz);
        assert_eq!(clusters[0].available_freqs_khz, before.available_freqs_khz);
    }

    #[test]
    fn read_policy_reflects_what_the_kernel_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_phone_sysfs(
            dir.path(),
            0,
            &[300_000, 1_190_400, 1_804_800],
            300_000,
            1_804_800,
        );
        let base = dir.path().join("cpu0/cpufreq");
        fs::write(base.join("scaling_max_freq"), "1190400\n").expect("write");

        let root = dir.path().to_path_buf();
        let policy = CpucmdBackend::read_policy_from(&root, "0-3").expect("politique lue");
        assert_eq!(policy.governor, "schedutil");
        assert_eq!(policy.min_freq_khz, 300_000);
        assert_eq!(policy.max_freq_khz, 1_190_400);

        // Le noyau a arrondi 1,25 GHz à 1,19 GHz : l'écart doit être explicite.
        let diff = policy
            .describe_mismatch("schedutil", 300_000, 1_250_000)
            .expect("écart détecté");
        assert!(
            diff.contains("1.19 GHz") && diff.contains("1.25 GHz"),
            "{diff}"
        );
        assert!(policy
            .describe_mismatch("schedutil", 300_000, 1_190_400)
            .is_none());
    }

    #[test]
    fn frequency_info_skips_cpus_without_cpufreq() {
        // Sortie réelle d'un hôte sans pilote cpufreq (conteneur de test).
        let output = "\
analyzing CPU 0:
  no or unknown cpufreq driver is active on this CPU
  CPUs which run at the same hardware frequency: Not Available
  CPUs which need to have their frequency coordinated by software: Not Available
  maximum transition latency:  Cannot determine or is not supported.
Not Available
  available cpufreq governors: Not Available
  Unable to determine current policy
  current CPU frequency: Unable to call hardware
  current CPU frequency:  Unable to call to kernel
  boost state support:
    Supported: no
    Active: no
";
        let clusters = CpucmdBackend::parse_frequency_info(output);
        assert!(
            clusters.is_empty(),
            "aucun cluster ne doit être inventé : {clusters:?}"
        );
    }

    #[test]
    fn frequency_info_skips_offline_cpus() {
        let output = "\
analyzing CPU 0:
  driver: qcom-cpufreq-hw
  CPUs which run at the same hardware frequency: 0-3
  hardware limits: 300000 kHz - 1.80 GHz
  available cpufreq governors: schedutil
  current policy: frequency should be within 300 MHz and 1.80 GHz.
  current CPU frequency: 1.02 GHz (asserted by call to hardware)
analyzing CPU 8:
  *is offline
";
        let clusters = CpucmdBackend::parse_frequency_info(output);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].cpulist, "0-3");
    }

    #[test]
    fn governors_are_filtered() {
        assert!(CpucmdBackend::parse_governor_list("Not Available").is_empty());
        assert_eq!(
            CpucmdBackend::parse_governor_list(
                "conservative ondemand userspace powersave performance schedutil"
            ),
            vec![
                "conservative",
                "ondemand",
                "userspace",
                "powersave",
                "performance",
                "schedutil"
            ]
        );
    }

    #[test]
    fn soc_temperature_ignores_non_cpu_zones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for (idx, (ztype, temp)) in [
            ("gpu-0-usr", "62000"),
            ("battery", "41000"),
            ("cpu-0-0-usr", "45500"),
            ("cpu-1-0-usr", "47200"),
        ]
        .iter()
        .enumerate()
        {
            let zone = root.join(format!("thermal_zone{idx}"));
            fs::create_dir(&zone).expect("zone");
            fs::write(zone.join("type"), ztype).expect("type");
            fs::write(zone.join("temp"), temp).expect("temp");
        }
        assert_eq!(CpucmdBackend::soc_temp_from(root), Some(47.2));
    }

    #[test]
    fn soc_temperature_none_when_only_non_cpu_zones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zone = dir.path().join("thermal_zone0");
        fs::create_dir(&zone).expect("zone");
        fs::write(zone.join("type"), "gpu-0-usr").expect("type");
        fs::write(zone.join("temp"), "62000").expect("temp");
        assert_eq!(CpucmdBackend::soc_temp_from(dir.path()), None);
    }

    #[test]
    fn service_state_mapping() {
        assert_eq!(CpucmdBackend::service_state_from("enabled\n"), Some(true));
        assert_eq!(CpucmdBackend::service_state_from("disabled\n"), Some(false));
        assert_eq!(CpucmdBackend::service_state_from("not-found\n"), None);
        assert_eq!(CpucmdBackend::service_state_from("masked\n"), None);
        assert_eq!(CpucmdBackend::service_state_from("static\n"), None);
    }

    #[test]
    fn cpu_load_excludes_guest_counters() {
        let mut reader = CpuLoadReader::default();
        // user nice system idle iowait irq softirq steal guest guest_nice
        assert_eq!(
            reader.sample_line("cpu  100 0 100 800 0 0 0 0 5000 5000"),
            None
        );
        // +300 jiffies dont 100 d'inactivité -> 66,7 % (les compteurs guest,
        // qui passent de 5000 à 9000, doivent être ignorés : sinon ~2 %).
        let load = reader
            .sample_line("cpu  200 0 200 900 0 0 0 0 9000 9000")
            .expect("charge calculable");
        assert!((load - 66.666).abs() < 0.01, "charge calculée : {load}");
    }

    #[test]
    fn mock_backend_keeps_its_state() {
        let backend = MockBackend::new();
        let before = backend.read_clusters().expect("clusters");
        assert_eq!(before[0].governor, "schedutil");
        backend
            .apply_cluster_policy("0-3", "powersave", 300_000, 1_080_000)
            .expect("apply");
        let after = backend.read_clusters().expect("clusters");
        assert_eq!(after[0].governor, "powersave");
        assert_eq!(after[0].max_freq_khz, 1_080_000);

        let states = backend.read_idle_states(0).expect("idle");
        assert!(!states[1].disabled);
        backend.set_idle_state("0-3", 1, false).expect("disable");
        let states = backend.read_idle_states(0).expect("idle");
        assert!(states[1].disabled, "l'état simulé doit rester désactivé");
    }
}
