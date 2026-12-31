use crate::model::{ClusterInfo, IdleMonitorSample, IdleState};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::process::Command;

/// Interface abstraite pour piloter `cpupower` (réel via CLI/pkexec ou simulé).
pub trait CpuBackend {
    fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String>;
    fn apply_cluster_policy(
        &self,
        cpulist: &str,
        governor: &str,
        min_khz: u64,
        max_khz: u64,
    ) -> Result<String, String>;

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String>;
    fn set_idle_state(&self, cpulist: &str, state_index: usize, enable: bool) -> Result<String, String>;
    fn sample_idle_monitor(&self) -> Result<Vec<IdleMonitorSample>, String>;

    fn read_soc_temp_c(&self) -> Option<f32>;
    fn is_service_enabled(&self) -> Option<bool>;
    fn write_systemd_config(&self, content: &str, enable: bool) -> Result<String, String>;
}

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
                format!("Échec (code {:?}) : autorisation refusée ou erreur cpupower.", out.status.code())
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
        let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_available_frequencies");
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
    pub fn parse_frequency_info(output: &str) -> Vec<ClusterInfo> {
        struct RawCpu {
            id: usize,
            driver: String,
            related: Vec<usize>,
            hw_min: u64,
            hw_max: u64,
            pol_min: u64,
            pol_max: u64,
            cur_khz: u64,
            governor: String,
            avail_govs: Vec<String>,
            avail_freqs: Vec<u64>,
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
                    driver: "unknown".to_string(),
                    related: vec![id],
                    hw_min: 0,
                    hw_max: 0,
                    pol_min: 0,
                    pol_max: 0,
                    cur_khz: 0,
                    governor: "schedutil".to_string(),
                    avail_govs: Vec::new(),
                    avail_freqs: Vec::new(),
                });
                continue;
            }

            let Some(cpu) = current.as_mut() else {
                continue;
            };

            if let Some(val) = trimmed.strip_prefix("driver:") {
                cpu.driver = val.trim().to_string();
            } else if trimmed.starts_with("CPUs which run at the same hardware frequency:")
                || trimmed.starts_with("CPUs which need to have their frequency coordinated by software:")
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
                }
            } else if trimmed.starts_with("available frequency steps:") {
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
                        cpu.avail_freqs = freqs;
                    }
                }
            } else if trimmed.starts_with("available cpufreq governors:") {
                if let Some(val) = trimmed.split(':').nth(1) {
                    let govs: Vec<String> = val
                        .split_whitespace()
                        .map(|s| s.to_string())
                        .collect();
                    if !govs.is_empty() {
                        cpu.avail_govs = govs;
                    }
                }
            } else if trimmed.starts_with("current policy: frequency should be within") {
                if let Some(rest) = trimmed.strip_prefix("current policy: frequency should be within") {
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
                        cpu.governor = gov.to_string();
                    }
                }
            } else if trimmed.starts_with("current CPU frequency:") {
                if let Some(after_colon) = trimmed.split(':').nth(1) {
                    let mut toks = after_colon.split_whitespace();
                    if let (Some(v), Some(u)) = (toks.next(), toks.next()) {
                        if let Some(khz) = Self::parse_freq_to_khz(v, u) {
                            cpu.cur_khz = khz;
                        }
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
            let cpulist = Self::format_cpulist(&rc.related);
            if by_cluster.contains_key(&cpulist) {
                continue;
            }
            let first_id = *rc.related.first().unwrap_or(&rc.id);
            let mut avail_freqs = rc.avail_freqs;
            if avail_freqs.is_empty() {
                avail_freqs = Self::read_sysfs_freqs(first_id);
            }
            let hw_min = if rc.hw_min > 0 {
                rc.hw_min
            } else {
                avail_freqs.first().copied().unwrap_or(300_000)
            };
            let hw_max = if rc.hw_max > 0 {
                rc.hw_max
            } else {
                avail_freqs.last().copied().unwrap_or(hw_min)
            };
            let pol_min = if rc.pol_min > 0 { rc.pol_min } else { hw_min };
            let pol_max = if rc.pol_max > 0 { rc.pol_max } else { hw_max };
            let cur_khz = if rc.cur_khz > 0 { rc.cur_khz } else { pol_min };
            let avail_govs = if rc.avail_govs.is_empty() {
                vec![rc.governor.clone()]
            } else {
                rc.avail_govs
            };

            let cluster_idx = by_cluster.len();
            let role_hint = match rc.related.len() {
                4 => "Efficiency",
                3 => "Performance",
                1 => "Prime",
                _ => "Cluster",
            };
            let label = format!("Cluster {cluster_idx} — {role_hint} (CPU {cpulist})");

            by_cluster.insert(
                cpulist.clone(),
                ClusterInfo {
                    id: first_id,
                    cpulist,
                    cpus: rc.related,
                    label,
                    driver: rc.driver,
                    cur_freq_khz: cur_khz,
                    min_freq_khz: pol_min,
                    max_freq_khz: pol_max,
                    hw_min_khz: hw_min,
                    hw_max_khz: hw_max,
                    available_freqs_khz: avail_freqs,
                    governor: rc.governor,
                    available_governors: avail_govs,
                },
            );
        }

        let mut clusters: Vec<ClusterInfo> = by_cluster.into_values().collect();
        clusters.sort_by_key(|c| c.id);
        // Renumérote proprement les labels dans l'ordre des IDs
        for (i, c) in clusters.iter_mut().enumerate() {
            let role_hint = match c.cpus.len() {
                4 => "Efficiency",
                3 => "Performance",
                1 => "Prime",
                _ => "Cluster",
            };
            c.label = format!("Cluster {i} — {role_hint} (CPU {})", c.cpulist);
        }
        clusters
    }

    /// Parse la sortie de `cpupower -c <cpu> idle-info`.
    pub fn parse_idle_info(output: &str) -> Vec<IdleState> {
        let mut states = Vec::new();
        let mut current: Option<IdleState> = None;

        for line in output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("state") {
                if let Some((idx_str, name_part)) = rest.split_once(':') {
                    if let Ok(index) = idx_str.trim().parse::<usize>() {
                        if let Some(prev) = current.take() {
                            states.push(prev);
                        }
                        let raw_name = name_part.trim();
                        let disabled = raw_name.contains("(disabled)");
                        let name = raw_name.replace("(disabled)", "").trim().to_string();
                        current = Some(IdleState {
                            index,
                            name,
                            description: String::new(),
                            latency_us: 0,
                            disabled,
                            time_us: 0,
                            usage: 0,
                        });
                        continue;
                    }
                }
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
            } else if trimmed.starts_with("Disabled:") {
                st.disabled = trimmed.contains("1") || trimmed.to_ascii_lowercase().contains("true");
            }
        }
        if let Some(prev) = current.take() {
            states.push(prev);
        }
        states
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
            } else if headers.get(1).map(|h| h.eq_ignore_ascii_case("CPU")).unwrap_or(false) {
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
        let clusters = Self::parse_frequency_info(&out);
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
            return Err("La fréquence min doit être inférieure ou égale à la fréquence max.".to_string());
        }
        let d_arg = format!("{min_khz}kHz");
        let u_arg = format!("{max_khz}kHz");
        Self::run_pkexec(
            "cpupower",
            &["-c", cpulist, "frequency-set", "-g", governor, "-d", &d_arg, "-u", &u_arg],
        )
    }

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String> {
        let cpu_s = cpu.to_string();
        let out = Self::run_read(&["-c", &cpu_s, "idle-info"])?;
        Ok(Self::parse_idle_info(&out))
    }

    fn set_idle_state(&self, cpulist: &str, state_index: usize, enable: bool) -> Result<String, String> {
        let flag = if enable { "-e" } else { "-d" };
        let idx_s = state_index.to_string();
        Self::run_pkexec("cpupower", &["-c", cpulist, "idle-set", flag, &idx_s])
    }

    fn sample_idle_monitor(&self) -> Result<Vec<IdleMonitorSample>, String> {
        // Mesure rapide de 0.5 s via `sleep 0.5` pour ne pas bloquer longtemps
        let out = Self::run_read(&["monitor", "-m", "Idle_Stats", "sleep", "0.5"])?;
        Ok(Self::parse_idle_monitor(&out))
    }

    fn read_soc_temp_c(&self) -> Option<f32> {
        let entries = fs::read_dir("/sys/class/thermal").ok()?;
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
            let is_cpu = ztype.contains("cpu")
                || ztype.contains("cpuss")
                || ztype.contains("soc")
                || ztype.contains("kryo");
            if !is_cpu && max_temp.is_some() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(entry.path().join("temp")) {
                if let Ok(milli) = raw.trim().parse::<f32>() {
                    let c = if milli > 200.0 { milli / 1000.0 } else { milli };
                    if (0.0..=130.0).contains(&c) {
                        max_temp = Some(match max_temp {
                            Some(prev) => prev.max(c),
                            None => c,
                        });
                    }
                }
            }
        }
        max_temp
    }

    fn is_service_enabled(&self) -> Option<bool> {
        let out = Command::new("systemctl")
            .args(["is-enabled", "cpupower.service"])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Some(s == "enabled")
    }

    fn write_systemd_config(&self, content: &str, enable: bool) -> Result<String, String> {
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
        temporary
            .flush()
            .map_err(|e| format!("Synchronisation de la configuration temporaire impossible : {e}"))?;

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
        Ok(format!("install cpupower-service.conf && {systemctl_result}"))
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
        let parts: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if parts.len() < 4 {
            return None;
        }
        let total: u64 = parts.iter().sum();
        let idle: u64 = parts[3] + parts.get(4).copied().unwrap_or(0);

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

/// Backend simulé (reproduit la topologie tri-cluster Snapdragon 865 / OnePlus 8).
pub struct MockBackend {
    state: std::cell::RefCell<(Vec<ClusterInfo>, BTreeMap<usize, Vec<IdleState>>, bool)>,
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
                cur_freq_khz: 1_075_200,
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
                cur_freq_khz: 1_478_400,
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
                cur_freq_khz: 1_075_200,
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
                c.cur_freq_khz = c.cur_freq_khz.clamp(min_khz, max_khz);
            }
        }
        Ok(format!(
            "[MOCK] pkexec cpupower -c {cpulist} frequency-set -g {governor} -d {min_khz}kHz -u {max_khz}kHz"
        ))
    }

    fn read_idle_states(&self, cpu: usize) -> Result<Vec<IdleState>, String> {
        Ok(self
            .state
            .borrow()
            .1
            .get(&cpu)
            .cloned()
            .unwrap_or_default())
    }

    fn set_idle_state(&self, cpulist: &str, state_index: usize, enable: bool) -> Result<String, String> {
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
        Ok(format!("[MOCK] pkexec cpupower -c {cpulist} idle-set {flag} {state_index}"))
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
