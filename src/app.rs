use crate::backend::CpuLoadReader;
use crate::model::{
    AppSettings, AppliedPolicy, ClusterDraft, ClusterInfo, ClusterProfile, IdleMonitorSample,
    IdleState, LogEntry, Profile, SystemStats, Tab,
};
use crate::profiles::{
    build_cpupower_service_conf, builtin_profiles, load_config, resolve_profile_for_cluster,
    save_config, StoredConfig,
};
use crate::worker::{BackendWorker, Request, Response};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Palette sombre OLED pensée pour l'AMOLED du OnePlus 8
const BG_OLED: Color32 = Color32::from_rgb(8, 9, 12);
const CARD_BG: Color32 = Color32::from_rgb(20, 23, 30);
const CARD_STROKE: Color32 = Color32::from_rgb(42, 48, 62);
const ACCENT_BLUE: Color32 = Color32::from_rgb(64, 156, 255);
const ACCENT_GREEN: Color32 = Color32::from_rgb(52, 211, 153);
const ACCENT_ORANGE: Color32 = Color32::from_rgb(251, 146, 60);
const ACCENT_RED: Color32 = Color32::from_rgb(248, 113, 113);
const TEXT_MUTED: Color32 = Color32::from_rgb(156, 163, 175);

const BANNER_LIFETIME: Duration = Duration::from_secs(8);
const MONITOR_INTERVAL: Duration = Duration::from_secs(2);

struct Banner {
    ok: bool,
    message: String,
    shown_at: Instant,
}

/// Action demandée depuis l'onglet Idle.
enum IdleAction {
    AskConfirm(usize),
    Cancel,
    Disable(usize),
    Enable(usize),
}

pub struct CpupowerApp {
    tab: Tab,
    settings: AppSettings,
    custom_profiles: Vec<Profile>,
    clusters: Vec<ClusterInfo>,
    drafts: BTreeMap<String, ClusterDraft>,
    apply_to_all: bool,

    // Idle
    selected_idle_cluster_idx: usize,
    idle_states: Vec<IdleState>,
    idle_monitor_active: bool,
    idle_monitor_samples: Vec<IdleMonitorSample>,
    last_monitor_sample: Instant,
    monitor_in_flight: bool,
    pending_idle_disable: Option<usize>,

    // Enregistrement de profil (onglet Clusters)
    show_save_profile_modal: bool,
    save_mode_update: bool,
    new_profile_name: String,
    new_profile_desc: String,
    selected_update_profile_idx: usize,
    pending_profile_delete: Option<usize>,

    // Système & rafraîchissement
    worker: BackendWorker,
    stats: SystemStats,
    load_reader: CpuLoadReader,
    last_refresh: Instant,
    snapshot_in_flight: bool,
    snapshot_sync_drafts: bool,
    pending_ops: usize,
    /// Paramètres envoyés par cluster, pour comparer avec ce que le noyau retient.
    pending_requests: BTreeMap<String, (String, u64, u64)>,
    /// Clusters dont le brouillon doit survivre au rafraîchissement suivant
    /// (une écriture refusée ne doit pas effacer la valeur choisie par l'utilisateur).
    keep_drafts: BTreeSet<String>,
    logs: Vec<LogEntry>,
    banner: Option<Banner>,
    backend_error: Option<String>,
    config_error: Option<String>,
    last_idle_error: Option<String>,
}

impl CpupowerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::configure_mobile_style(&cc.egui_ctx);
        let (cfg, config_error) = load_config();

        // Une mesure de charge a besoin de deux échantillons : on prend la référence
        // tout de suite pour afficher une valeur dès la première frame.
        let mut load_reader = CpuLoadReader::default();
        let _ = load_reader.sample();
        std::thread::sleep(Duration::from_millis(120));

        let mut app = Self {
            tab: Tab::Profiles,
            worker: BackendWorker::spawn(cfg.settings.use_mock_backend),
            settings: cfg.settings,
            custom_profiles: cfg.custom_profiles,
            clusters: Vec::new(),
            drafts: BTreeMap::new(),
            apply_to_all: false,
            selected_idle_cluster_idx: 0,
            idle_states: Vec::new(),
            idle_monitor_active: false,
            idle_monitor_samples: Vec::new(),
            last_monitor_sample: Instant::now(),
            monitor_in_flight: false,
            pending_idle_disable: None,
            show_save_profile_modal: false,
            save_mode_update: false,
            new_profile_name: String::new(),
            new_profile_desc: String::new(),
            selected_update_profile_idx: 0,
            pending_profile_delete: None,
            stats: SystemStats::default(),
            load_reader,
            last_refresh: Instant::now(),
            snapshot_in_flight: false,
            snapshot_sync_drafts: true,
            pending_ops: 0,
            pending_requests: BTreeMap::new(),
            keep_drafts: BTreeSet::new(),
            logs: Vec::new(),
            banner: None,
            backend_error: None,
            config_error,
            last_idle_error: None,
        };
        app.request_snapshot(true);
        app
    }

    fn configure_mobile_style(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG_OLED;
        visuals.window_fill = CARD_BG;
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(31, 36, 48);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 51, 68);
        visuals.widgets.active.bg_fill = ACCENT_BLUE;
        visuals.widgets.inactive.corner_radius = CornerRadius::same(10);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(10);
        visuals.widgets.active.corner_radius = CornerRadius::same(10);
        ctx.set_visuals(visuals);

        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(14.0, 12.0);
        style.spacing.interact_size = Vec2::new(44.0, 44.0);
        style.spacing.slider_rail_height = 8.0;
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(15.5));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(15.5));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(13.0));
        ctx.set_style(style);
    }

    fn now_hms() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    }

    fn push_log(&mut self, command: String, ok: bool, message: String) {
        self.banner = Some(Banner {
            ok,
            message: message.clone(),
            shown_at: Instant::now(),
        });
        self.logs.insert(
            0,
            LogEntry {
                timestamp: Self::now_hms(),
                command,
                ok,
                message,
            },
        );
        if self.logs.len() > 40 {
            self.logs.truncate(40);
        }
    }

    fn persist_config(&mut self) {
        let cfg = StoredConfig {
            settings: self.settings.clone(),
            custom_profiles: self.custom_profiles.clone(),
        };
        match save_config(&cfg) {
            Ok(_) => self.config_error = None,
            Err(e) => self.push_log("save_config".to_string(), false, e),
        }
    }

    fn all_profiles(&self) -> Vec<Profile> {
        let mut list = builtin_profiles();
        list.extend(self.custom_profiles.clone());
        list
    }

    // ---- Échanges avec le thread de travail ------------------------------------

    fn request_snapshot(&mut self, sync_drafts: bool) {
        if self.snapshot_in_flight {
            self.snapshot_sync_drafts |= sync_drafts;
            return;
        }
        let idle_index = if self.clusters.is_empty() {
            Some(0)
        } else {
            Some(self.selected_idle_cluster_idx.min(self.clusters.len() - 1))
        };
        if self.worker.send(Request::Snapshot { idle_index }) {
            self.snapshot_in_flight = true;
            self.snapshot_sync_drafts = sync_drafts;
        }
        if let Some(load) = self.load_reader.sample() {
            self.stats.cpu_usage_pct = Some(load);
        }
        self.last_refresh = Instant::now();
    }

    fn set_mock_backend(&mut self, mock: bool) {
        self.keep_drafts.clear();
        self.settings.use_mock_backend = mock;
        self.worker.send(Request::SetMock(mock));
        self.persist_config();
        self.request_snapshot(true);
    }

    fn drain_worker(&mut self) {
        while let Some(response) = self.worker.try_recv() {
            match response {
                Response::Snapshot(snapshot) => self.apply_snapshot(*snapshot),
                Response::Applied {
                    cpulist,
                    result,
                    applied,
                } => {
                    self.pending_ops = self.pending_ops.saturating_sub(1);
                    match result {
                        Ok(cmd) => {
                            self.keep_drafts.remove(&cpulist);
                            let requested = self.pending_requests.remove(&cpulist);
                            match (requested, applied) {
                                (Some((gov, min_khz, max_khz)), Some(policy)) => {
                                    match policy.describe_mismatch(&gov, min_khz, max_khz) {
                                        // Écart réel : le noyau a arrondi ou refusé.
                                        Some(diff) => self.push_log(
                                            cmd,
                                            false,
                                            format!(
                                                "CPU {cpulist} : le noyau a retenu {} — {diff}.",
                                                policy_summary(&policy)
                                            ),
                                        ),
                                        None => self.push_log(
                                            cmd,
                                            true,
                                            format!(
                                                "Réglage appliqué sur CPU {cpulist} : {}.",
                                                policy_summary(&policy)
                                            ),
                                        ),
                                    }
                                }
                                _ => self.push_log(
                                    cmd,
                                    true,
                                    format!("Réglage appliqué sur CPU {cpulist}."),
                                ),
                            }
                        }
                        Err(err) => {
                            // On garde la valeur choisie : l'utilisateur peut réessayer.
                            self.keep_drafts.insert(cpulist.clone());
                            self.pending_requests.remove(&cpulist);
                            self.push_log(
                                format!("cpupower -c {cpulist} frequency-set"),
                                false,
                                err,
                            );
                        }
                    }
                    self.finish_pending_ops();
                }
                Response::IdleSet {
                    cpulist,
                    index,
                    enable,
                    result,
                } => {
                    self.pending_ops = self.pending_ops.saturating_sub(1);
                    match result {
                        Ok(cmd) => self.push_log(
                            cmd,
                            true,
                            format!(
                                "État idle {index} {} sur CPU {cpulist}.",
                                if enable { "activé" } else { "désactivé" }
                            ),
                        ),
                        Err(err) => self.push_log("cpupower idle-set".to_string(), false, err),
                    }
                    self.finish_pending_ops();
                }
                Response::ServiceConf { enable, result } => {
                    self.pending_ops = self.pending_ops.saturating_sub(1);
                    match result {
                        Ok(cmd) => self.push_log(
                            cmd,
                            true,
                            if enable {
                                "Configuration sauvegardée et cpupower.service activé.".to_string()
                            } else {
                                "cpupower.service désactivé.".to_string()
                            },
                        ),
                        Err(err) => {
                            self.push_log("systemctl cpupower.service".to_string(), false, err)
                        }
                    }
                    self.finish_pending_ops();
                }
                Response::Monitor(result) => {
                    self.monitor_in_flight = false;
                    match result {
                        Ok(samples) => self.idle_monitor_samples = samples,
                        Err(e) => {
                            self.push_log("cpupower monitor -m Idle_Stats".to_string(), false, e);
                            self.idle_monitor_active = false;
                        }
                    }
                    self.last_monitor_sample = Instant::now();
                }
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: crate::worker::Snapshot) {
        self.snapshot_in_flight = false;
        match snapshot.clusters {
            Ok(clusters) => {
                self.backend_error = None;
                if self.snapshot_sync_drafts || self.drafts.is_empty() {
                    self.drafts.clear();
                    for c in &clusters {
                        self.drafts.insert(c.cpulist.clone(), ClusterDraft::from(c));
                    }
                }
                self.clusters = clusters;
            }
            Err(e) => {
                // Pas de données valides : on n'affiche surtout pas les valeurs
                // précédentes (ou simulées) comme si elles étaient réelles.
                self.backend_error = Some(e);
                self.clusters.clear();
                self.drafts.clear();
                self.idle_states.clear();
            }
        }
        self.stats.soc_temp_c = snapshot.soc_temp_c;
        self.stats.cpupower_service_enabled = snapshot.service_enabled;
        match snapshot.idle_states {
            Some(Ok(states)) => {
                self.idle_states = states;
                self.last_idle_error = None;
            }
            Some(Err(e)) => {
                self.idle_states.clear();
                // Une entrée de journal par message distinct : pas d'inondation à 1 Hz.
                if self.last_idle_error.as_deref() != Some(e.as_str()) {
                    self.last_idle_error = Some(e.clone());
                    self.push_log("cpupower idle-info".to_string(), false, e);
                }
            }
            None => {}
        }
    }

    fn finish_pending_ops(&mut self) {
        if self.pending_ops == 0 {
            self.request_snapshot(true);
        }
    }

    fn apply_profile(&mut self, profile: &Profile) {
        let clusters_snapshot = self.clusters.clone();
        if clusters_snapshot.is_empty() {
            self.push_log(
                "apply_profile".to_string(),
                false,
                "Aucun cluster cpufreq détecté : rien à appliquer.".to_string(),
            );
            return;
        }
        let mut sent = 0usize;
        for c in &clusters_snapshot {
            let resolved = resolve_profile_for_cluster(profile, c);
            if self.worker.send(Request::ApplyPolicy {
                cpulist: c.cpulist.clone(),
                governor: resolved.governor.clone(),
                min_khz: resolved.min_freq_khz,
                max_khz: resolved.max_freq_khz,
            }) {
                self.pending_requests.insert(
                    c.cpulist.clone(),
                    (
                        resolved.governor,
                        resolved.min_freq_khz,
                        resolved.max_freq_khz,
                    ),
                );
                self.pending_ops += 1;
                sent += 1;
            }
        }
        if sent > 0 {
            self.banner = Some(Banner {
                ok: true,
                message: format!(
                    "Profil « {} » en cours d'application sur {sent} cluster(s)…",
                    profile.name
                ),
                shown_at: Instant::now(),
            });
        }
    }

    fn apply_cluster_draft(&mut self, cpulist: &str) {
        let Some(draft) = self.drafts.get(cpulist).cloned() else {
            return;
        };
        let targets: Vec<ClusterInfo> = if self.apply_to_all {
            self.clusters.clone()
        } else {
            self.clusters
                .iter()
                .filter(|c| c.cpulist == cpulist)
                .cloned()
                .collect()
        };

        let mut sent = 0usize;
        for t in targets {
            let min_f = t.snap_freq(draft.min_freq_khz);
            let max_f = t.snap_freq(draft.max_freq_khz).max(min_f);
            let gov = if t.available_governors.is_empty()
                || t.available_governors.contains(&draft.governor)
            {
                draft.governor.clone()
            } else {
                t.governor.clone()
            };
            if self.worker.send(Request::ApplyPolicy {
                cpulist: t.cpulist.clone(),
                governor: gov.clone(),
                min_khz: min_f,
                max_khz: max_f,
            }) {
                self.pending_requests
                    .insert(t.cpulist.clone(), (gov, min_f, max_f));
                self.pending_ops += 1;
                sent += 1;
            }
        }
        if sent == 0 {
            self.push_log(
                "apply_cluster_draft".to_string(),
                false,
                "Aucune commande n'a pu être envoyée.".to_string(),
            );
        } else if self.apply_to_all && sent > 1 {
            self.banner = Some(Banner {
                ok: true,
                message: format!(
                    "Application sur {sent} clusters : une authentification Polkit par cluster."
                ),
                shown_at: Instant::now(),
            });
        }
    }

    fn delete_profile(&mut self, custom_idx: usize) {
        self.pending_profile_delete = None;
        if custom_idx >= self.custom_profiles.len() {
            return;
        }
        let removed = self.custom_profiles.remove(custom_idx);
        self.persist_config();
        self.push_log(
            "delete_profile".to_string(),
            true,
            format!("Profil « {} » supprimé.", removed.name),
        );
    }

    fn card_frame() -> egui::Frame {
        egui::Frame::NONE
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0_f32, CARD_STROKE))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(14))
    }

    fn governor_color(gov: &str) -> Color32 {
        match gov {
            "powersave" => ACCENT_GREEN,
            "performance" => ACCENT_ORANGE,
            "schedutil" | "ondemand" => ACCENT_BLUE,
            _ => TEXT_MUTED,
        }
    }

    // ---- Interface -------------------------------------------------------------

    fn render_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("CPU Power").size(20.0).strong());
                let subtitle = if self.settings.use_mock_backend {
                    "Mode simulation • SM8250"
                } else {
                    "Arch Linux ARM • cpupower + Polkit"
                };
                ui.label(RichText::new(subtitle).size(12.5).color(TEXT_MUTED));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let refresh_btn = egui::Button::new(RichText::new("↻").size(18.0))
                    .min_size(Vec2::new(44.0, 44.0));
                if ui.add(refresh_btn).clicked() {
                    self.keep_drafts.clear();
                    self.request_snapshot(true);
                }
                if self.pending_ops > 0 || self.snapshot_in_flight {
                    ui.add(egui::Spinner::new().size(16.0));
                }
            });
        });

        if let Some(banner) = &self.banner {
            let color = if banner.ok { ACCENT_GREEN } else { ACCENT_RED };
            egui::Frame::NONE
                .fill(Color32::from_rgb(20, 24, 34))
                .stroke(Stroke::new(1.0_f32, color))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&banner.message).size(13.0).color(color))
                            .wrap(),
                    );
                });
        }

        // Clone the error before creating the UI closure: the closure can mutate
        // `self` when the user switches to the mock backend.
        if let Some(err) = self.backend_error.clone() {
            egui::Frame::NONE
                .fill(Color32::from_rgb(40, 18, 20))
                .stroke(Stroke::new(1.0_f32, ACCENT_RED))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Erreur backend : {err}"))
                                .size(13.0)
                                .color(ACCENT_RED),
                        )
                        .wrap(),
                    );
                    if ui.button("Activer le mode simulation (test)").clicked() {
                        self.set_mock_backend(true);
                    }
                });
        }

        if let Some(err) = self.config_error.clone() {
            egui::Frame::NONE
                .fill(Color32::from_rgb(40, 32, 18))
                .stroke(Stroke::new(1.0_f32, ACCENT_ORANGE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Configuration : {err}"))
                                .size(13.0)
                                .color(ACCENT_ORANGE),
                        )
                        .wrap(),
                    );
                });
        }
    }

    fn render_bottom_nav(&mut self, ui: &mut egui::Ui) {
        ui.columns(4, |cols| {
            let items = [
                (Tab::Profiles, "Profils"),
                (Tab::Clusters, "Clusters"),
                (Tab::Idle, "Idle"),
                (Tab::Settings, "Réglages"),
            ];
            for (idx, (tab, label)) in items.into_iter().enumerate() {
                let active = self.tab == tab;
                let fill = if active {
                    Color32::from_rgb(32, 60, 96)
                } else {
                    CARD_BG
                };
                let text_color = if active { ACCENT_BLUE } else { Color32::WHITE };
                let btn =
                    egui::Button::new(RichText::new(label).size(14.0).color(text_color).strong())
                        .fill(fill)
                        .stroke(Stroke::new(
                            if active { 1.5_f32 } else { 1.0_f32 },
                            if active { ACCENT_BLUE } else { CARD_STROKE },
                        ))
                        .min_size(Vec2::new(cols[idx].available_width(), 48.0));
                if cols[idx].add(btn).clicked() {
                    self.tab = tab;
                    self.pending_profile_delete = None;
                    self.pending_idle_disable = None;
                    self.request_snapshot(false);
                }
            }
        });
    }

    fn render_profiles_tab(&mut self, ui: &mut egui::Ui) {
        Self::card_frame().show(ui, |ui| {
            ui.columns(2, |cols| {
                cols[0].label(
                    RichText::new("Température SoC")
                        .size(13.0)
                        .color(TEXT_MUTED),
                );
                let temp_text = self
                    .stats
                    .soc_temp_c
                    .map(|t| format!("{t:.1} °C"))
                    .unwrap_or_else(|| "N/D".to_string());
                let temp_col = match self.stats.soc_temp_c {
                    Some(t) if t >= 70.0 => ACCENT_RED,
                    Some(t) if t >= 55.0 => ACCENT_ORANGE,
                    Some(_) => ACCENT_GREEN,
                    None => TEXT_MUTED,
                };
                cols[0].label(RichText::new(temp_text).size(24.0).color(temp_col).strong());

                cols[1].label(RichText::new("Charge CPU").size(13.0).color(TEXT_MUTED));
                let load_text = self
                    .stats
                    .cpu_usage_pct
                    .map(|l| format!("{l:.0} %"))
                    .unwrap_or_else(|| "N/D".to_string());
                cols[1].label(
                    RichText::new(load_text)
                        .size(24.0)
                        .color(ACCENT_BLUE)
                        .strong(),
                );
            });
        });

        ui.add_space(4.0);
        ui.label(RichText::new("Profils rapides").size(17.0).strong());

        let profiles = self.all_profiles();
        let builtin_count = profiles.iter().filter(|p| p.builtin).count();
        let mut to_apply: Option<Profile> = None;
        let mut delete_request: Option<usize> = None;
        let mut delete_confirm: Option<usize> = None;
        let mut cancel_delete = false;

        for (idx, p) in profiles.iter().enumerate() {
            let custom_idx = idx.checked_sub(builtin_count).filter(|_| !p.builtin);
            let confirming = custom_idx.is_some() && custom_idx == self.pending_profile_delete;
            Self::card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&p.name).size(17.0).strong());
                    let kind = if p.builtin { "intégré" } else { "perso" };
                    ui.label(
                        RichText::new(format!("({kind})"))
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                });
                // Description enveloppée : elle ne passe plus sous le bouton.
                ui.add(
                    egui::Label::new(RichText::new(&p.description).size(13.0).color(TEXT_MUTED))
                        .wrap(),
                );
                ui.label(
                    RichText::new(format!("Governor cible : {}", p.default_governor))
                        .size(12.5)
                        .color(Self::governor_color(&p.default_governor)),
                );
                ui.add_space(4.0);

                if confirming {
                    ui.label(
                        RichText::new("Supprimer définitivement ce profil ?")
                            .size(12.5)
                            .color(ACCENT_ORANGE),
                    );
                }
                let apply_width = if custom_idx.is_some() {
                    (ui.available_width() - 118.0).max(120.0)
                } else {
                    ui.available_width()
                };
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Appliquer").strong())
                                .fill(Color32::from_rgb(28, 72, 128))
                                .min_size(Vec2::new(apply_width, 44.0)),
                        )
                        .clicked()
                    {
                        to_apply = Some(p.clone());
                    }
                    if let Some(custom_idx) = custom_idx {
                        let label = if confirming { "Confirmer ✕" } else { "✕" };
                        let width = if confirming { 108.0 } else { 44.0 };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(label).color(ACCENT_RED))
                                    .min_size(Vec2::new(width, 44.0)),
                            )
                            .clicked()
                        {
                            if confirming {
                                delete_confirm = Some(custom_idx);
                            } else {
                                delete_request = Some(custom_idx);
                            }
                        }
                    }
                });
                if confirming && ui.small_button("Annuler la suppression").clicked() {
                    cancel_delete = true;
                }
            });
        }

        if let Some(p) = to_apply {
            self.apply_profile(&p);
        }
        if let Some(idx) = delete_request {
            self.pending_profile_delete = Some(idx);
        }
        if let Some(idx) = delete_confirm {
            self.delete_profile(idx);
        }
        if cancel_delete {
            self.pending_profile_delete = None;
        }

        ui.add_space(4.0);
        ui.label(RichText::new("État des clusters").size(17.0).strong());

        if self.clusters.is_empty() {
            ui.label(
                RichText::new("Aucun cluster cpufreq détecté.")
                    .size(13.0)
                    .color(TEXT_MUTED),
            );
        }

        for c in &self.clusters {
            Self::card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&c.label).size(15.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(&c.governor)
                                .size(13.0)
                                .color(Self::governor_color(&c.governor))
                                .strong(),
                        );
                    });
                });
                ui.label(RichText::new(c.format_cur_freq()).size(22.0).strong());
                let pb = egui::ProgressBar::new(c.cur_ratio())
                    .desired_height(10.0)
                    .fill(Self::governor_color(&c.governor));
                ui.add(pb);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Min : {}",
                            ClusterInfo::format_freq(c.min_freq_khz)
                        ))
                        .size(12.5)
                        .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Max : {}",
                                ClusterInfo::format_freq(c.max_freq_khz)
                            ))
                            .size(12.5)
                            .color(TEXT_MUTED),
                        );
                    });
                });
            });
        }
    }

    fn render_clusters_tab(&mut self, ui: &mut egui::Ui) {
        Self::card_frame().show(ui, |ui| {
            ui.checkbox(
                &mut self.apply_to_all,
                RichText::new("Appliquer le réglage à tous les clusters").size(14.5),
            );
            ui.add_space(4.0);
            let save_btn = egui::Button::new(
                RichText::new("💾 Sauvegarder comme profil…")
                    .size(15.0)
                    .strong(),
            )
            .fill(Color32::from_rgb(24, 92, 68))
            .min_size(Vec2::new(ui.available_width(), 46.0));
            if ui.add(save_btn).clicked() {
                self.show_save_profile_modal = !self.show_save_profile_modal;
                if self.custom_profiles.is_empty() {
                    self.save_mode_update = false;
                }
            }
        });

        if self.show_save_profile_modal {
            Self::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Enregistrer la configuration actuelle")
                        .size(16.0)
                        .strong(),
                );
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.save_mode_update, false, "Nouveau profil");
                    ui.add_enabled_ui(!self.custom_profiles.is_empty(), |ui| {
                        ui.selectable_value(
                            &mut self.save_mode_update,
                            true,
                            "Mettre à jour existant",
                        );
                    });
                });

                if !self.save_mode_update {
                    ui.label(RichText::new("Nom du profil").size(13.0).color(TEXT_MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_profile_name)
                            .hint_text("ex: Jeu, Lecture, Nuit…")
                            .desired_width(f32::INFINITY),
                    );
                    ui.label(
                        RichText::new("Description (optionnelle)")
                            .size(13.0)
                            .color(TEXT_MUTED),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_profile_desc)
                            .hint_text("ex: Petits cœurs fluides, Prime bridé")
                            .desired_width(f32::INFINITY),
                    );
                } else if !self.custom_profiles.is_empty() {
                    if self.selected_update_profile_idx >= self.custom_profiles.len() {
                        self.selected_update_profile_idx = 0;
                    }
                    let current_name = self.custom_profiles[self.selected_update_profile_idx]
                        .name
                        .clone();
                    egui::ComboBox::from_id_salt("update_profile_combo")
                        .selected_text(current_name)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for (i, p) in self.custom_profiles.iter().enumerate() {
                                ui.selectable_value(
                                    &mut self.selected_update_profile_idx,
                                    i,
                                    &p.name,
                                );
                            }
                        });
                }

                ui.horizontal(|ui| {
                    let confirm_btn = egui::Button::new(RichText::new("Enregistrer").strong())
                        .fill(ACCENT_GREEN)
                        .min_size(Vec2::new(130.0, 44.0));
                    if ui.add(confirm_btn).clicked() {
                        self.commit_save_profile();
                    }
                    if ui
                        .add(egui::Button::new("Annuler").min_size(Vec2::new(96.0, 44.0)))
                        .clicked()
                    {
                        self.show_save_profile_modal = false;
                    }
                });
            });
        }

        let clusters_snapshot = self.clusters.clone();
        let apply_to_all = self.apply_to_all;
        let show_preview = self.settings.show_command_preview;
        let mut apply_target: Option<String> = None;

        for c in &clusters_snapshot {
            let draft = self
                .drafts
                .entry(c.cpulist.clone())
                .or_insert_with(|| ClusterDraft::from(c));

            Self::card_frame().show(ui, |ui| {
                ui.label(RichText::new(&c.label).size(16.0).strong());
                ui.label(
                    RichText::new(format!(
                        "Actuel : {} • Pilote : {}",
                        c.format_cur_freq(),
                        c.driver
                    ))
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(4.0);

                ui.label(RichText::new("Governor").size(13.0).color(TEXT_MUTED));
                egui::ComboBox::from_id_salt(format!("gov_{}", c.cpulist))
                    .selected_text(draft.governor.clone())
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        if c.available_governors.is_empty() {
                            ui.label(
                                RichText::new("Aucun governor rapporté par cpupower")
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                            );
                        }
                        for g in &c.available_governors {
                            ui.selectable_value(&mut draft.governor, g.clone(), g);
                        }
                    });

                ui.label(
                    RichText::new(format!(
                        "Fréquence min : {}",
                        ClusterInfo::format_freq(draft.min_freq_khz)
                    ))
                    .size(13.5),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new("−").min_size(Vec2::new(44.0, 44.0)))
                        .clicked()
                    {
                        draft.min_freq_khz = Self::step_freq(c, draft.min_freq_khz, -1);
                    }
                    let mut mn = draft.min_freq_khz as f64;
                    if ui
                        .add_sized(
                            Vec2::new((ui.available_width() - 56.0).max(100.0), 36.0),
                            egui::Slider::new(&mut mn, c.hw_min_khz as f64..=c.hw_max_khz as f64)
                                .show_value(false),
                        )
                        .changed()
                    {
                        draft.min_freq_khz = c.snap_freq(mn as u64);
                    }
                    if ui
                        .add(egui::Button::new("+").min_size(Vec2::new(44.0, 44.0)))
                        .clicked()
                    {
                        draft.min_freq_khz = Self::step_freq(c, draft.min_freq_khz, 1);
                    }
                });
                if draft.min_freq_khz > draft.max_freq_khz {
                    draft.max_freq_khz = draft.min_freq_khz;
                }

                ui.label(
                    RichText::new(format!(
                        "Fréquence max : {}",
                        ClusterInfo::format_freq(draft.max_freq_khz)
                    ))
                    .size(13.5),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new("−").min_size(Vec2::new(44.0, 44.0)))
                        .clicked()
                    {
                        draft.max_freq_khz = Self::step_freq(c, draft.max_freq_khz, -1);
                    }
                    let mut mx = draft.max_freq_khz as f64;
                    if ui
                        .add_sized(
                            Vec2::new((ui.available_width() - 56.0).max(100.0), 36.0),
                            egui::Slider::new(&mut mx, c.hw_min_khz as f64..=c.hw_max_khz as f64)
                                .show_value(false),
                        )
                        .changed()
                    {
                        draft.max_freq_khz = c.snap_freq(mx as u64);
                    }
                    if ui
                        .add(egui::Button::new("+").min_size(Vec2::new(44.0, 44.0)))
                        .clicked()
                    {
                        draft.max_freq_khz = Self::step_freq(c, draft.max_freq_khz, 1);
                    }
                });
                if draft.max_freq_khz < draft.min_freq_khz {
                    draft.min_freq_khz = draft.max_freq_khz;
                }

                if show_preview {
                    // « Appliquer à tous » émet une commande par cluster : l'aperçu
                    // liste donc les commandes réelles au lieu d'un `-c all` trompeur.
                    let preview = if apply_to_all {
                        clusters_snapshot
                            .iter()
                            .map(|t| {
                                let min_f = t.snap_freq(draft.min_freq_khz);
                                let max_f = t.snap_freq(draft.max_freq_khz).max(min_f);
                                format!(
                                    "pkexec cpupower -c {} frequency-set -g {} -d {min_f}kHz -u {max_f}kHz",
                                    t.cpulist, draft.governor
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        format!(
                            "pkexec cpupower -c {} frequency-set -g {} -d {}kHz -u {}kHz",
                            c.cpulist, draft.governor, draft.min_freq_khz, draft.max_freq_khz
                        )
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(preview).size(11.5).monospace().color(TEXT_MUTED),
                        )
                        .wrap(),
                    );
                }

                let btn_label = if apply_to_all {
                    "Appliquer à tous les clusters"
                } else {
                    "Appliquer ce cluster"
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(btn_label).strong())
                            .fill(Color32::from_rgb(28, 72, 128))
                            .min_size(Vec2::new(ui.available_width(), 44.0)),
                    )
                    .clicked()
                {
                    apply_target = Some(c.cpulist.clone());
                }
            });
        }

        if let Some(cpulist) = apply_target {
            self.apply_cluster_draft(&cpulist);
        }
    }

    fn step_freq(cluster: &ClusterInfo, current_khz: u64, delta: isize) -> u64 {
        if !cluster.available_freqs_khz.is_empty() {
            let snapped = cluster.snap_freq(current_khz);
            let idx = cluster
                .available_freqs_khz
                .iter()
                .position(|&f| f == snapped)
                .unwrap_or(0) as isize;
            let next = (idx + delta).clamp(0, cluster.available_freqs_khz.len() as isize - 1);
            cluster.available_freqs_khz[next as usize]
        } else {
            let step: i64 = 100_000 * (delta as i64);
            let next = (current_khz as i64 + step)
                .clamp(cluster.hw_min_khz as i64, cluster.hw_max_khz as i64);
            next as u64
        }
    }

    /// Un nom de profil déjà utilisé (intégré ou perso) est refusé.
    fn profile_name_exists(list: &[Profile], name: &str) -> bool {
        let needle = name.trim().to_lowercase();
        list.iter().any(|p| p.name.trim().to_lowercase() == needle)
    }

    /// Pourcentage (0..=100) d'une fréquence dans la plage matérielle d'un cluster.
    fn freq_pct(cluster: &ClusterInfo, khz: u64) -> u8 {
        let span = cluster.hw_max_khz.saturating_sub(cluster.hw_min_khz);
        if span == 0 {
            return 100;
        }
        let clamped = khz.clamp(cluster.hw_min_khz, cluster.hw_max_khz);
        (((clamped - cluster.hw_min_khz) * 100) / span) as u8
    }

    fn commit_save_profile(&mut self) {
        let mut map = BTreeMap::new();
        let mut default_gov = "schedutil".to_string();
        for (i, c) in self.clusters.iter().enumerate() {
            let draft = self
                .drafts
                .get(&c.cpulist)
                .cloned()
                .unwrap_or_else(|| ClusterDraft::from(c));
            if i == 0 {
                default_gov = draft.governor.clone();
            }
            map.insert(
                c.cpulist.clone(),
                ClusterProfile {
                    governor: draft.governor,
                    min_freq_khz: draft.min_freq_khz,
                    max_freq_khz: draft.max_freq_khz,
                },
            );
        }

        // Repli en pourcentage : si la topologie change (mise à jour de noyau, autre
        // appareil), le profil garde des limites proportionnelles au lieu de 0..100 %.
        let reference = self.clusters.first().and_then(|c| {
            let draft = self.drafts.get(&c.cpulist)?;
            Some((
                Self::freq_pct(c, draft.min_freq_khz),
                Self::freq_pct(c, draft.max_freq_khz),
            ))
        });

        if self.save_mode_update {
            let idx = self.selected_update_profile_idx;
            let Some(name) = self.custom_profiles.get(idx).map(|p| p.name.clone()) else {
                self.push_log(
                    "update_profile".to_string(),
                    false,
                    "Aucun profil à mettre à jour.".to_string(),
                );
                return;
            };
            if let Some(existing) = self.custom_profiles.get_mut(idx) {
                existing.default_governor = default_gov;
                existing.clusters = map;
                if let Some((min_pct, max_pct)) = reference {
                    existing.default_min_pct = Some(min_pct);
                    existing.default_max_pct = Some(max_pct);
                }
            }
            self.persist_config();
            self.push_log(
                "update_profile".to_string(),
                true,
                format!("Profil « {name} » mis à jour."),
            );
            self.show_save_profile_modal = false;
        } else {
            let name = self.new_profile_name.trim().to_string();
            if name.is_empty() {
                self.push_log(
                    "save_profile".to_string(),
                    false,
                    "Veuillez saisir un nom pour le nouveau profil.".to_string(),
                );
                return;
            }
            if Self::profile_name_exists(&self.all_profiles(), &name) {
                self.push_log(
                    "save_profile".to_string(),
                    false,
                    format!("Un profil nommé « {name} » existe déjà."),
                );
                return;
            }
            let desc = if self.new_profile_desc.trim().is_empty() {
                "Profil personnalisé sauvegardé depuis Clusters.".to_string()
            } else {
                self.new_profile_desc.trim().to_string()
            };
            self.custom_profiles.push(Profile {
                name: name.clone(),
                description: desc,
                builtin: false,
                default_governor: default_gov,
                default_min_pct: reference.map(|(min_pct, _)| min_pct),
                default_max_pct: reference.map(|(_, max_pct)| max_pct),
                clusters: map,
            });
            self.new_profile_name.clear();
            self.new_profile_desc.clear();
            self.persist_config();
            self.push_log(
                "create_profile".to_string(),
                true,
                format!("Nouveau profil « {name} » créé."),
            );
            self.show_save_profile_modal = false;
        }
    }

    fn render_idle_tab(&mut self, ui: &mut egui::Ui) {
        if self.clusters.is_empty() {
            ui.label("Aucun cluster détecté.");
            return;
        }
        if self.selected_idle_cluster_idx >= self.clusters.len() {
            self.selected_idle_cluster_idx = 0;
        }

        let mut reload = false;
        Self::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Cluster analysé")
                    .size(13.0)
                    .color(TEXT_MUTED),
            );
            let selected_label = self.clusters[self.selected_idle_cluster_idx].label.clone();
            let mut changed = false;
            egui::ComboBox::from_id_salt("idle_cluster_combo")
                .selected_text(selected_label)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for (i, c) in self.clusters.iter().enumerate() {
                        if ui
                            .selectable_value(&mut self.selected_idle_cluster_idx, i, &c.label)
                            .changed()
                        {
                            changed = true;
                        }
                    }
                });
            if changed {
                reload = true;
            }
            ui.label(
                RichText::new("⚠ Désactiver un état de veille profond augmente la consommation.")
                    .size(12.5)
                    .color(ACCENT_ORANGE),
            );
        });
        if reload {
            self.idle_states.clear();
            self.request_snapshot(false);
        }

        let target_cpulist = self
            .clusters
            .get(self.selected_idle_cluster_idx)
            .map(|c| c.cpulist.clone())
            .unwrap_or_default();
        let mut action: Option<IdleAction> = None;

        if self.idle_states.is_empty() {
            Self::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Aucun état de veille rapporté pour ce cluster.")
                        .size(14.0)
                        .strong(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "cpuidle n'expose aucun état pour ces CPU, ou la lecture a échoué \
                             (détail dans le journal de l'onglet Réglages).",
                        )
                        .size(12.5)
                        .color(TEXT_MUTED),
                    )
                    .wrap(),
                );
            });
        }

        for st in &self.idle_states {
            let confirming = self.pending_idle_disable == Some(st.index);
            Self::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new(format!("State {} : {}", st.index, st.name))
                        .size(15.5)
                        .strong(),
                );
                if !st.description.is_empty() {
                    ui.label(RichText::new(&st.description).size(12.5).color(TEXT_MUTED));
                }
                ui.label(
                    RichText::new(format!(
                        "Latence : {} µs • Usage : {}",
                        st.latency_us, st.usage
                    ))
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(4.0);

                if st.index == 0 {
                    ui.label(
                        RichText::new("État de veille de base : non désactivable.")
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                    return;
                }

                if st.disabled {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Réactiver").strong())
                                .fill(Color32::from_rgb(24, 92, 68))
                                .min_size(Vec2::new(ui.available_width(), 44.0)),
                        )
                        .clicked()
                    {
                        action = Some(IdleAction::Enable(st.index));
                    }
                } else if confirming {
                    ui.label(
                        RichText::new(
                            "Confirmer la désactivation ? Cela augmente la consommation.",
                        )
                        .size(12.5)
                        .color(ACCENT_ORANGE),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Confirmer").strong())
                                    .fill(Color32::from_rgb(96, 40, 40))
                                    .min_size(Vec2::new(140.0, 44.0)),
                            )
                            .clicked()
                        {
                            action = Some(IdleAction::Disable(st.index));
                        }
                        if ui
                            .add(egui::Button::new("Annuler").min_size(Vec2::new(96.0, 44.0)))
                            .clicked()
                        {
                            action = Some(IdleAction::Cancel);
                        }
                    });
                } else if ui
                    .add(
                        egui::Button::new(RichText::new("Désactiver").strong())
                            .fill(Color32::from_rgb(76, 32, 32))
                            .min_size(Vec2::new(ui.available_width(), 44.0)),
                    )
                    .clicked()
                {
                    action = Some(IdleAction::AskConfirm(st.index));
                }
            });
        }

        match action {
            Some(IdleAction::AskConfirm(idx)) => self.pending_idle_disable = Some(idx),
            Some(IdleAction::Cancel) => self.pending_idle_disable = None,
            Some(IdleAction::Disable(idx)) => {
                self.pending_idle_disable = None;
                if self.worker.send(Request::SetIdleState {
                    cpulist: target_cpulist,
                    index: idx,
                    enable: false,
                }) {
                    self.pending_ops += 1;
                }
            }
            Some(IdleAction::Enable(idx)) => {
                if self.worker.send(Request::SetIdleState {
                    cpulist: target_cpulist,
                    index: idx,
                    enable: true,
                }) {
                    self.pending_ops += 1;
                }
            }
            None => {}
        }

        ui.add_space(4.0);
        Self::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Statistiques de résidence (Idle_Stats)")
                    .size(16.0)
                    .strong(),
            );
            ui.horizontal(|ui| {
                let mon_label = if self.idle_monitor_active {
                    "⏸ Pause suivi"
                } else {
                    "▶ Suivi périodique"
                };
                if ui
                    .add(egui::Button::new(mon_label).min_size(Vec2::new(140.0, 44.0)))
                    .clicked()
                {
                    self.idle_monitor_active = !self.idle_monitor_active;
                    self.last_monitor_sample = Instant::now();
                }
                let measure = ui.add_enabled(
                    !self.monitor_in_flight,
                    egui::Button::new("Mesurer maintenant").min_size(Vec2::new(140.0, 44.0)),
                );
                if measure.clicked() {
                    self.request_monitor_sample();
                }
            });
            if self.monitor_in_flight {
                ui.label(
                    RichText::new("Mesure en cours (0,5 s) dans le thread de fond…")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
            }

            for s in &self.idle_monitor_samples {
                ui.label(RichText::new(format!("CPU {}", s.cpu)).size(13.5).strong());
                let line = s
                    .residencies
                    .iter()
                    .map(|(k, v)| format!("{k}: {v:.1}%"))
                    .collect::<Vec<_>>()
                    .join("   •   ");
                ui.add(egui::Label::new(RichText::new(line).size(12.5).color(TEXT_MUTED)).wrap());
            }
        });
    }

    fn request_monitor_sample(&mut self) {
        if self.monitor_in_flight {
            return;
        }
        if self.worker.send(Request::MonitorSample) {
            self.monitor_in_flight = true;
        }
        self.last_monitor_sample = Instant::now();
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        Self::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Rafraîchissement & Batterie")
                    .size(16.0)
                    .strong(),
            );
            ui.horizontal_wrapped(|ui| {
                for (val, label) in [
                    (0.0, "Manuel"),
                    (0.5, "0.5 s"),
                    (1.0, "1 s"),
                    (2.0, "2 s"),
                    (5.0, "5 s"),
                ] {
                    if ui
                        .selectable_value(&mut self.settings.refresh_secs, val, label)
                        .changed()
                    {
                        self.persist_config();
                    }
                }
            });
            if ui
                .checkbox(
                    &mut self.settings.pause_when_unfocused,
                    "Mettre en pause quand l'application est en arrière-plan",
                )
                .changed()
            {
                self.persist_config();
            }
            if ui
                .checkbox(
                    &mut self.settings.show_command_preview,
                    "Afficher l'aperçu des commandes cpupower",
                )
                .changed()
            {
                self.persist_config();
            }
            let mut mock = self.settings.use_mock_backend;
            if ui
                .checkbox(
                    &mut mock,
                    "Mode simulation (Mock SM8250, sans cpupower réel)",
                )
                .changed()
            {
                self.set_mock_backend(mock);
            }
        });

        Self::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Persistance au démarrage (systemd)")
                    .size(16.0)
                    .strong(),
            );
            let status_str = match self.stats.cpupower_service_enabled {
                Some(true) => "cpupower.service : activé",
                Some(false) => "cpupower.service : désactivé",
                None => "cpupower.service : état inconnu (unité absente ?)",
            };
            ui.label(RichText::new(status_str).size(13.0).color(TEXT_MUTED));

            let conf_preview = build_cpupower_service_conf(&self.clusters);
            ui.label(
                RichText::new("/etc/default/cpupower-service.conf")
                    .size(12.5)
                    .color(ACCENT_BLUE),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(&conf_preview)
                        .size(12.0)
                        .monospace()
                        .color(TEXT_MUTED),
                )
                .wrap(),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "cpupower.service n'applique qu'un governor et une plage uniques : \
                         les limites par cluster figurent en commentaire.",
                    )
                    .size(11.5)
                    .color(TEXT_MUTED),
                )
                .wrap(),
            );

            let busy = self.pending_ops > 0;
            ui.horizontal(|ui| {
                let write_btn = ui.add_enabled(
                    !busy,
                    egui::Button::new(RichText::new("Écrire & Activer").strong())
                        .fill(Color32::from_rgb(28, 72, 128))
                        .min_size(Vec2::new(140.0, 44.0)),
                );
                if write_btn.clicked()
                    && self.worker.send(Request::WriteServiceConf {
                        content: conf_preview.clone(),
                        enable: true,
                    })
                {
                    self.pending_ops += 1;
                }
                let disable_btn = ui.add_enabled(
                    !busy,
                    egui::Button::new("Désactiver").min_size(Vec2::new(110.0, 44.0)),
                );
                if disable_btn.clicked()
                    && self.worker.send(Request::WriteServiceConf {
                        content: conf_preview.clone(),
                        enable: false,
                    })
                {
                    self.pending_ops += 1;
                }
            });
        });

        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Sécurité").size(16.0).strong());
            if ui
                .add(
                    egui::Button::new("↺ Réinitialiser vers « Équilibré »")
                        .min_size(Vec2::new(ui.available_width(), 44.0)),
                )
                .clicked()
            {
                if let Some(bal) = builtin_profiles()
                    .into_iter()
                    .find(|p| p.name == "Équilibré")
                {
                    self.apply_profile(&bal);
                }
            }
        });

        Self::card_frame().show(ui, |ui| {
            ui.label(
                RichText::new("Journal des dernières actions")
                    .size(16.0)
                    .strong(),
            );
            if self.logs.is_empty() {
                ui.label(
                    RichText::new("Aucune action exécutée pour l'instant.")
                        .size(13.0)
                        .color(TEXT_MUTED),
                );
            } else {
                for entry in self.logs.iter().take(12) {
                    let col = if entry.ok { ACCENT_GREEN } else { ACCENT_RED };
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("[{}] {}", entry.timestamp, entry.message))
                                .size(12.5)
                                .color(col),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&entry.command)
                                .size(11.0)
                                .monospace()
                                .color(TEXT_MUTED),
                        )
                        .wrap(),
                    );
                }
            }
        });
    }
}

impl eframe::App for CpupowerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_worker();

        let focused = ctx.input(|i| i.focused);
        let should_poll = !self.settings.pause_when_unfocused || focused;
        let mut repaint_in: Option<Duration> = None;

        if should_poll && self.settings.refresh_secs > 0.0 {
            let interval = Duration::from_secs_f32(self.settings.refresh_secs);
            let idle = self.pending_ops == 0 && !self.snapshot_in_flight;
            if idle && self.last_refresh.elapsed() >= interval {
                self.request_snapshot(false);
            }
            repaint_in = Some(interval);
        }

        if should_poll && self.idle_monitor_active && self.tab == Tab::Idle {
            if !self.monitor_in_flight && self.last_monitor_sample.elapsed() >= MONITOR_INTERVAL {
                self.request_monitor_sample();
            }
            repaint_in = Some(repaint_in.map_or(MONITOR_INTERVAL, |d| d.min(MONITOR_INTERVAL)));
        }

        if self.snapshot_in_flight || self.monitor_in_flight || self.pending_ops > 0 {
            repaint_in = Some(Duration::from_millis(100));
        }
        if let Some(banner) = &self.banner {
            if banner.shown_at.elapsed() < BANNER_LIFETIME {
                repaint_in = Some(Duration::from_millis(500));
            } else {
                self.banner = None;
            }
        }

        egui::TopBottomPanel::top("header_panel")
            .frame(
                egui::Frame::NONE
                    .fill(BG_OLED)
                    .inner_margin(Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.render_header(ui);
            });

        egui::TopBottomPanel::bottom("nav_panel")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(12, 14, 19))
                    .stroke(Stroke::new(1.0_f32, CARD_STROKE))
                    .inner_margin(Margin::same(8)),
            )
            .show(ctx, |ui| {
                self.render_bottom_nav(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG_OLED)
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.tab {
                            Tab::Profiles => self.render_profiles_tab(ui),
                            Tab::Clusters => self.render_clusters_tab(ui),
                            Tab::Idle => self.render_idle_tab(ui),
                            Tab::Settings => self.render_settings_tab(ui),
                        }
                        ui.add_space(16.0);
                    });
            });

        if let Some(delay) = repaint_in {
            ctx.request_repaint_after(delay);
        }
    }
}

fn policy_summary(policy: &AppliedPolicy) -> String {
    format!(
        "{} · {}–{}",
        policy.governor,
        ClusterInfo::format_freq(policy.min_freq_khz),
        ClusterInfo::format_freq(policy.max_freq_khz)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster() -> ClusterInfo {
        ClusterInfo {
            id: 0,
            cpulist: "0-3".to_string(),
            cpus: vec![0, 1, 2, 3],
            label: "Cluster 0".to_string(),
            driver: "qcom-cpufreq-hw".to_string(),
            cur_freq_khz: Some(1_020_000),
            min_freq_khz: 300_000,
            max_freq_khz: 1_800_000,
            hw_min_khz: 300_000,
            hw_max_khz: 1_800_000,
            available_freqs_khz: vec![300_000, 1_020_000, 1_440_000, 1_800_000],
            governor: "schedutil".to_string(),
            available_governors: vec!["schedutil".to_string()],
        }
    }

    #[test]
    fn step_freq_walks_available_steps() {
        let c = cluster();
        assert_eq!(CpupowerApp::step_freq(&c, 300_000, 1), 1_020_000);
        assert_eq!(CpupowerApp::step_freq(&c, 1_020_000, -1), 300_000);
        // Bornes respectées.
        assert_eq!(CpupowerApp::step_freq(&c, 1_800_000, 1), 1_800_000);
        assert_eq!(CpupowerApp::step_freq(&c, 300_000, -1), 300_000);
    }

    #[test]
    fn step_freq_uses_a_fixed_step_without_available_list() {
        let mut c = cluster();
        c.available_freqs_khz.clear();
        assert_eq!(CpupowerApp::step_freq(&c, 1_000_000, 1), 1_100_000);
        assert_eq!(CpupowerApp::step_freq(&c, 1_000_000, -1), 900_000);
        assert_eq!(CpupowerApp::step_freq(&c, 1_800_000, 1), 1_800_000);
    }

    #[test]
    fn freq_pct_is_relative_to_the_hardware_range() {
        let c = cluster();
        assert_eq!(CpupowerApp::freq_pct(&c, 300_000), 0);
        assert_eq!(CpupowerApp::freq_pct(&c, 1_800_000), 100);
        assert_eq!(CpupowerApp::freq_pct(&c, 1_050_000), 50);
        // Hors plage -> borné.
        assert_eq!(CpupowerApp::freq_pct(&c, 10_000), 0);
        assert_eq!(CpupowerApp::freq_pct(&c, 9_999_999), 100);
    }

    #[test]
    fn duplicate_profile_names_are_detected() {
        let list = builtin_profiles();
        assert!(CpupowerApp::profile_name_exists(&list, "Éco"));
        assert!(CpupowerApp::profile_name_exists(&list, "éco"));
        assert!(!CpupowerApp::profile_name_exists(&list, "Nuit"));
    }
}
