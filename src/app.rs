use crate::backend::{CpuBackend, CpuLoadReader, CpucmdBackend, MockBackend};
use crate::model::{
    AppSettings, ClusterDraft, ClusterInfo, ClusterProfile, IdleMonitorSample, IdleState, LogEntry,
    Profile, SystemStats, Tab,
};
use crate::profiles::{
    build_cpupower_service_conf, builtin_profiles, load_config, resolve_profile_for_cluster,
    save_config, StoredConfig,
};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use std::collections::BTreeMap;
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

    // Save Profile modal state (dans Clusters & Fréquences)
    show_save_profile_modal: bool,
    save_mode_update: bool,
    new_profile_name: String,
    new_profile_desc: String,
    selected_update_profile_idx: usize,

    // Système & Refresh
    stats: SystemStats,
    load_reader: CpuLoadReader,
    last_refresh: Instant,
    logs: Vec<LogEntry>,
    banner: Option<(bool, String)>,
    backend_error: Option<String>,
}

impl CpupowerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::configure_mobile_style(&cc.egui_ctx);
        let cfg = load_config();
        let mut app = Self {
            tab: Tab::Profiles,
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
            show_save_profile_modal: false,
            save_mode_update: false,
            new_profile_name: String::new(),
            new_profile_desc: String::new(),
            selected_update_profile_idx: 0,
            stats: SystemStats::default(),
            load_reader: CpuLoadReader::default(),
            last_refresh: Instant::now(),
            logs: Vec::new(),
            banner: None,
            backend_error: None,
        };
        app.refresh_all(true);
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
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::proportional(15.5),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::proportional(15.5),
        );
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional(20.0),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::proportional(13.0),
        );
        ctx.set_style(style);
    }

    fn backend(&self) -> Box<dyn CpuBackend> {
        if self.settings.use_mock_backend {
            Box::new(MockBackend::new())
        } else {
            Box::new(CpucmdBackend)
        }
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
        self.banner = Some((ok, message.clone()));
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
        if let Err(e) = save_config(&cfg) {
            self.push_log("save_config".to_string(), false, e);
        }
    }

    fn all_profiles(&self) -> Vec<Profile> {
        let mut list = builtin_profiles();
        list.extend(self.custom_profiles.clone());
        list
    }

    fn refresh_all(&mut self, sync_drafts: bool) {
        let backend = self.backend();
        match backend.read_clusters() {
            Ok(clusters) => {
                self.backend_error = None;
                if sync_drafts || self.drafts.is_empty() {
                    self.drafts.clear();
                    for c in &clusters {
                        self.drafts.insert(c.cpulist.clone(), ClusterDraft::from(c));
                    }
                }
                self.clusters = clusters;
            }
            Err(e) => {
                self.backend_error = Some(e);
            }
        }

        self.stats.soc_temp_c = backend.read_soc_temp_c();
        if let Some(load) = self.load_reader.sample() {
            self.stats.cpu_usage_pct = Some(load);
        }
        self.stats.cpupower_service_enabled = backend.is_service_enabled();

        if let Some(cluster) = self.clusters.get(self.selected_idle_cluster_idx) {
            match backend.read_idle_states(cluster.id) {
                Ok(states) => self.idle_states = states,
                Err(e) => self.push_log("cpupower idle-info".to_string(), false, e),
            }
        }
        self.last_refresh = Instant::now();
    }

    fn apply_profile(&mut self, profile: &Profile) {
        let backend = self.backend();
        let clusters_snapshot = self.clusters.clone();
        let mut ok_count = 0usize;
        for c in &clusters_snapshot {
            let resolved = resolve_profile_for_cluster(profile, c);
            match backend.apply_cluster_policy(
                &c.cpulist,
                &resolved.governor,
                resolved.min_freq_khz,
                resolved.max_freq_khz,
            ) {
                Ok(cmd) => {
                    ok_count += 1;
                    self.push_log(
                        cmd,
                        true,
                        format!("Profil « {} » appliqué sur CPU {}.", profile.name, c.cpulist),
                    );
                }
                Err(err) => {
                    self.push_log(
                        format!("cpupower -c {} frequency-set", c.cpulist),
                        false,
                        err,
                    );
                    break;
                }
            }
        }
        if ok_count > 0 {
            self.refresh_all(true);
        }
    }

    fn apply_cluster_draft(&mut self, cpulist: &str) {
        let Some(draft) = self.drafts.get(cpulist).cloned() else {
            return;
        };
        let backend = self.backend();
        let targets: Vec<ClusterInfo> = if self.apply_to_all {
            self.clusters.clone()
        } else {
            self.clusters
                .iter()
                .filter(|c| c.cpulist == cpulist)
                .cloned()
                .collect()
        };

        for t in targets {
            let min_f = t.snap_freq(draft.min_freq_khz);
            let max_f = t.snap_freq(draft.max_freq_khz).max(min_f);
            let gov = if t.available_governors.contains(&draft.governor) {
                draft.governor.clone()
            } else {
                t.governor.clone()
            };
            match backend.apply_cluster_policy(&t.cpulist, &gov, min_f, max_f) {
                Ok(cmd) => {
                    self.push_log(
                        cmd,
                        true,
                        format!("Réglage appliqué sur CPU {}.", t.cpulist),
                    );
                }
                Err(err) => {
                    self.push_log(
                        format!("cpupower -c {} frequency-set", t.cpulist),
                        false,
                        err,
                    );
                    return;
                }
            }
        }
        self.refresh_all(true);
    }

    fn card_frame() -> egui::Frame {
        egui::Frame::NONE
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, CARD_STROKE))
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
                    self.refresh_all(false);
                }
            });
        });

        if let Some((ok, msg)) = &self.banner {
            let color = if *ok { ACCENT_GREEN } else { ACCENT_RED };
            egui::Frame::NONE
                .fill(Color32::from_rgb(20, 24, 34))
                .stroke(Stroke::new(1.0, color))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(msg).size(13.0).color(color));
                    });
                });
        }

        // Clone the error before creating the UI closure: the closure can mutate
        // `self` when the user switches to the mock backend.
        if let Some(err) = self.backend_error.clone() {
            egui::Frame::NONE
                .fill(Color32::from_rgb(40, 18, 20))
                .stroke(Stroke::new(1.0, ACCENT_RED))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(RichText::new(format!("Erreur backend : {err}")).size(13.0).color(ACCENT_RED));
                    if ui.button("Activer le mode simulation (test)").clicked() {
                        self.settings.use_mock_backend = true;
                        self.persist_config();
                        self.refresh_all(true);
                    }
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
                let btn = egui::Button::new(RichText::new(label).size(14.0).color(text_color).strong())
                    .fill(fill)
                    .stroke(Stroke::new(
                        if active { 1.5 } else { 1.0 },
                        if active { ACCENT_BLUE } else { CARD_STROKE },
                    ))
                    .min_size(Vec2::new(cols[idx].available_width(), 48.0));
                if cols[idx].add(btn).clicked() {
                    self.tab = tab;
                    if tab == Tab::Idle {
                        self.refresh_all(false);
                    }
                }
            }
        });
    }

    fn render_profiles_tab(&mut self, ui: &mut egui::Ui) {
        // Carte état global (Température + Charge CPU)
        Self::card_frame().show(ui, |ui| {
            ui.columns(2, |cols| {
                cols[0].label(RichText::new("Température SoC").size(13.0).color(TEXT_MUTED));
                let temp_text = self
                    .stats
                    .soc_temp_c
                    .map(|t| format!("{t:.1} °C"))
                    .unwrap_or_else(|| "N/D".to_string());
                let temp_col = match self.stats.soc_temp_c {
                    Some(t) if t >= 70.0 => ACCENT_RED,
                    Some(t) if t >= 55.0 => ACCENT_ORANGE,
                    _ => ACCENT_GREEN,
                };
                cols[0].label(RichText::new(temp_text).size(24.0).color(temp_col).strong());

                cols[1].label(RichText::new("Charge CPU").size(13.0).color(TEXT_MUTED));
                let load_text = self
                    .stats
                    .cpu_usage_pct
                    .map(|l| format!("{l:.0} %"))
                    .unwrap_or_else(|| "—".to_string());
                cols[1].label(RichText::new(load_text).size(24.0).color(ACCENT_BLUE).strong());
            });
        });

        ui.add_space(4.0);
        ui.label(RichText::new("Profils rapides").size(17.0).strong());

        let profiles = self.all_profiles();
        let mut to_apply: Option<Profile> = None;
        let mut to_delete: Option<String> = None;

        for p in &profiles {
            Self::card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        let badge_col = Self::governor_color(&p.default_governor);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&p.name).size(17.0).strong());
                            let kind = if p.builtin { "intégré" } else { "perso" };
                            ui.label(RichText::new(format!("({kind})")).size(12.0).color(TEXT_MUTED));
                        });
                        ui.label(RichText::new(&p.description).size(13.0).color(TEXT_MUTED));
                        ui.label(
                            RichText::new(format!("Governor cible : {}", p.default_governor))
                                .size(12.5)
                                .color(badge_col),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Appliquer").strong())
                                    .fill(Color32::from_rgb(28, 72, 128))
                                    .min_size(Vec2::new(98.0, 44.0)),
                            )
                            .clicked()
                        {
                            to_apply = Some(p.clone());
                        }
                        if !p.builtin {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("✕").color(ACCENT_RED))
                                        .min_size(Vec2::new(40.0, 44.0)),
                                )
                                .clicked()
                            {
                                to_delete = Some(p.name.clone());
                            }
                        }
                    });
                });
            });
        }

        if let Some(p) = to_apply {
            self.apply_profile(&p);
        }
        if let Some(name) = to_delete {
            self.custom_profiles.retain(|p| p.name != name);
            self.persist_config();
            self.push_log(
                "delete_profile".to_string(),
                true,
                format!("Profil « {name} » supprimé."),
            );
        }

        ui.add_space(4.0);
        ui.label(RichText::new("État des clusters").size(17.0).strong());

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
                ui.label(
                    RichText::new(ClusterInfo::format_freq(c.cur_freq_khz))
                        .size(22.0)
                        .strong(),
                );
                let pb = egui::ProgressBar::new(c.cur_ratio())
                    .desired_height(10.0)
                    .fill(Self::governor_color(&c.governor));
                ui.add(pb);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Min : {}", ClusterInfo::format_freq(c.min_freq_khz)))
                            .size(12.5)
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("Max : {}", ClusterInfo::format_freq(c.max_freq_khz)))
                                .size(12.5)
                                .color(TEXT_MUTED),
                        );
                    });
                });
            });
        }
    }

    fn render_clusters_tab(&mut self, ui: &mut egui::Ui) {
        // Barre d'actions : Synchroniser + Sauvegarder profil
        Self::card_frame().show(ui, |ui| {
            ui.checkbox(
                &mut self.apply_to_all,
                RichText::new("Appliquer le réglage à tous les clusters").size(14.5),
            );
            ui.add_space(4.0);
            let save_btn = egui::Button::new(
                RichText::new("💾 Sauvegarder comme profil…").size(15.0).strong(),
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

        // Formulaire intégré : créer nouveau profil OU mettre à jour un profil existant
        if self.show_save_profile_modal {
            Self::card_frame().show(ui, |ui| {
                ui.label(RichText::new("Enregistrer la configuration actuelle").size(16.0).strong());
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
                    ui.label(RichText::new("Description (optionnelle)").size(13.0).color(TEXT_MUTED));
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
                                ui.selectable_value(&mut self.selected_update_profile_idx, i, &p.name);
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

        // Cartes de réglage par cluster
        let clusters_snapshot = self.clusters.clone();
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
                        ClusterInfo::format_freq(c.cur_freq_khz),
                        c.driver
                    ))
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
                ui.add_space(4.0);

                // Governor
                ui.label(RichText::new("Governor").size(13.0).color(TEXT_MUTED));
                egui::ComboBox::from_id_salt(format!("gov_{}", c.cpulist))
                    .selected_text(&draft.governor)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for g in &c.available_governors {
                            ui.selectable_value(&mut draft.governor, g.clone(), g);
                        }
                    });

                // Fréquence MIN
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

                // Fréquence MAX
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

                if self.settings.show_command_preview {
                    let target = if self.apply_to_all {
                        "all"
                    } else {
                        c.cpulist.as_str()
                    };
                    let preview = format!(
                        "pkexec cpupower -c {target} frequency-set -g {} -d {}kHz -u {}kHz",
                        draft.governor, draft.min_freq_khz, draft.max_freq_khz
                    );
                    ui.label(RichText::new(preview).size(11.5).monospace().color(TEXT_MUTED));
                }

                let btn_label = if self.apply_to_all {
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

        if self.save_mode_update {
            if let Some(existing) = self.custom_profiles.get_mut(self.selected_update_profile_idx) {
                existing.default_governor = default_gov;
                existing.clusters = map;
                let updated_name = existing.name.clone();
                self.persist_config();
                self.push_log(
                    "update_profile".to_string(),
                    true,
                    format!("Profil « {updated_name} » mis à jour."),
                );
                self.show_save_profile_modal = false;
            }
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
                default_min_pct: None,
                default_max_pct: None,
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

        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Cluster analysé").size(13.0).color(TEXT_MUTED));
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
                self.refresh_all(false);
            }
            ui.label(
                RichText::new("⚠ Désactiver un état de veille profond augmente la consommation.")
                    .size(12.5)
                    .color(ACCENT_ORANGE),
            );
        });

        let target_cpulist = self.clusters[self.selected_idle_cluster_idx].cpulist.clone();
        let mut toggle_req: Option<(usize, bool)> = None;

        for st in &self.idle_states {
            Self::card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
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
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let enabled = !st.disabled;
                        let label = if enabled { "Actif" } else { "Désactivé" };
                        let fill = if enabled {
                            Color32::from_rgb(24, 92, 68)
                        } else {
                            Color32::from_rgb(76, 32, 32)
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(label).strong())
                                    .fill(fill)
                                    .min_size(Vec2::new(96.0, 44.0)),
                            )
                            .clicked()
                        {
                            toggle_req = Some((st.index, !enabled));
                        }
                    });
                });
            });
        }

        if let Some((idx, enable)) = toggle_req {
            let backend = self.backend();
            match backend.set_idle_state(&target_cpulist, idx, enable) {
                Ok(cmd) => {
                    self.push_log(
                        cmd,
                        true,
                        format!(
                            "État idle {idx} {} sur CPU {target_cpulist}.",
                            if enable { "activé" } else { "désactivé" }
                        ),
                    );
                    self.refresh_all(false);
                }
                Err(err) => {
                    self.push_log("cpupower idle-set".to_string(), false, err);
                }
            }
        }

        ui.add_space(4.0);
        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Statistiques de résidence (Idle_Stats)").size(16.0).strong());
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
                if ui
                    .add(egui::Button::new("Mesurer maintenant").min_size(Vec2::new(140.0, 44.0)))
                    .clicked()
                {
                    self.run_monitor_sample();
                }
            });

            for s in &self.idle_monitor_samples {
                ui.label(
                    RichText::new(format!("CPU {}", s.cpu))
                        .size(13.5)
                        .strong(),
                );
                let line = s
                    .residencies
                    .iter()
                    .map(|(k, v)| format!("{k}: {v:.1}%"))
                    .collect::<Vec<_>>()
                    .join("   •   ");
                ui.label(RichText::new(line).size(12.5).color(TEXT_MUTED));
            }
        });
    }

    fn run_monitor_sample(&mut self) {
        let backend = self.backend();
        match backend.sample_idle_monitor() {
            Ok(samples) => {
                self.idle_monitor_samples = samples;
            }
            Err(e) => {
                self.push_log("cpupower monitor -m Idle_Stats".to_string(), false, e);
                self.idle_monitor_active = false;
            }
        }
        self.last_monitor_sample = Instant::now();
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        // Rafraîchissement
        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Rafraîchissement & Batterie").size(16.0).strong());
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
            if ui
                .checkbox(
                    &mut self.settings.use_mock_backend,
                    "Mode simulation (Mock SM8250, sans cpupower réel)",
                )
                .changed()
            {
                self.persist_config();
                self.refresh_all(true);
            }
        });

        // Persistance systemd
        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Persistance au démarrage (systemd)").size(16.0).strong());
            let status_str = match self.stats.cpupower_service_enabled {
                Some(true) => "cpupower.service : activé",
                Some(false) => "cpupower.service : désactivé",
                None => "cpupower.service : état inconnu",
            };
            ui.label(RichText::new(status_str).size(13.0).color(TEXT_MUTED));

            let conf_preview = build_cpupower_service_conf(&self.clusters);
            ui.label(
                RichText::new("/etc/default/cpupower-service.conf")
                    .size(12.5)
                    .color(ACCENT_BLUE),
            );
            ui.label(RichText::new(&conf_preview).size(12.0).monospace().color(TEXT_MUTED));

            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Écrire & Activer").strong())
                            .fill(Color32::from_rgb(28, 72, 128))
                            .min_size(Vec2::new(140.0, 44.0)),
                    )
                    .clicked()
                {
                    let backend = self.backend();
                    match backend.write_systemd_config(&conf_preview, true) {
                        Ok(cmd) => self.push_log(
                            cmd,
                            true,
                            "Configuration sauvegardée et cpupower.service activé.".to_string(),
                        ),
                        Err(e) => self.push_log("systemctl enable cpupower".to_string(), false, e),
                    }
                    self.refresh_all(false);
                }
                if ui
                    .add(egui::Button::new("Désactiver").min_size(Vec2::new(110.0, 44.0)))
                    .clicked()
                {
                    let backend = self.backend();
                    match backend.write_systemd_config(&conf_preview, false) {
                        Ok(cmd) => self.push_log(
                            cmd,
                            true,
                            "cpupower.service désactivé.".to_string(),
                        ),
                        Err(e) => self.push_log("systemctl disable cpupower".to_string(), false, e),
                    }
                    self.refresh_all(false);
                }
            });
        });

        // Reset rapide
        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Sécurité").size(16.0).strong());
            if ui
                .add(
                    egui::Button::new("↺ Réinitialiser vers « Équilibré »")
                        .min_size(Vec2::new(ui.available_width(), 44.0)),
                )
                .clicked()
            {
                if let Some(bal) = builtin_profiles().into_iter().find(|p| p.name == "Équilibré") {
                    self.apply_profile(&bal);
                }
            }
        });

        // Journal
        Self::card_frame().show(ui, |ui| {
            ui.label(RichText::new("Journal des dernières actions").size(16.0).strong());
            if self.logs.is_empty() {
                ui.label(RichText::new("Aucune action exécutée pour l'instant.").size(13.0).color(TEXT_MUTED));
            } else {
                for entry in self.logs.iter().take(12) {
                    let col = if entry.ok { ACCENT_GREEN } else { ACCENT_RED };
                    ui.label(
                        RichText::new(format!("[{}] {}", entry.timestamp, entry.message))
                            .size(12.5)
                            .color(col),
                    );
                    ui.label(RichText::new(&entry.command).size(11.0).monospace().color(TEXT_MUTED));
                }
            }
        });
    }
}

impl eframe::App for CpupowerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let focused = ctx.input(|i| i.focused);
        let should_poll = !self.settings.pause_when_unfocused || focused;

        if should_poll && self.settings.refresh_secs > 0.0 {
            let interval = Duration::from_secs_f32(self.settings.refresh_secs);
            if self.last_refresh.elapsed() >= interval {
                self.refresh_all(false);
            }
            ctx.request_repaint_after(interval);
        }

        if should_poll && self.idle_monitor_active && self.tab == Tab::Idle {
            if self.last_monitor_sample.elapsed() >= Duration::from_secs(2) {
                self.run_monitor_sample();
            }
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        egui::TopBottomPanel::top("header_panel")
            .frame(egui::Frame::NONE.fill(BG_OLED).inner_margin(Margin::same(12)))
            .show(ctx, |ui| {
                self.render_header(ui);
            });

        egui::TopBottomPanel::bottom("nav_panel")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(12, 14, 19))
                    .stroke(Stroke::new(1.0, CARD_STROKE))
                    .inner_margin(Margin::same(8)),
            )
            .show(ctx, |ui| {
                self.render_bottom_nav(ui);
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BG_OLED).inner_margin(Margin::symmetric(12, 6)))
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
    }
}
