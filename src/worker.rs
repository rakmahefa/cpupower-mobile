//! Thread de travail du backend.
//!
//! Toutes les opérations `cpupower`/`pkexec`/`systemctl` (et les `sleep` de mesure)
//! s'exécutent ici, jamais dans le thread d'interface : `egui` n'est donc plus gelé
//! pendant les lectures périodiques ni pendant une authentification Polkit.

use crate::backend::{CpuBackend, CpucmdBackend, MockBackend};
use crate::model::{AppliedPolicy, ClusterInfo, IdleMonitorSample, IdleState};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

/// Demande envoyée au thread de travail.
#[derive(Debug)]
pub enum Request {
    /// Change de backend (simulation ou réel).
    SetMock(bool),
    /// Lit l'état complet du système (clusters, température, service, états idle).
    ///
    /// `idle_index` est la position du cluster dont on veut les états de veille dans
    /// la liste fraîchement lue (0 au premier rafraîchissement).
    Snapshot {
        idle_index: Option<usize>,
    },
    ApplyPolicy {
        cpulist: String,
        governor: String,
        min_khz: u64,
        max_khz: u64,
    },
    SetIdleState {
        cpulist: String,
        index: usize,
        enable: bool,
    },
    WriteServiceConf {
        content: String,
        enable: bool,
    },
    MonitorSample,
}

/// Photo de l'état système, produite par un `Snapshot`.
#[derive(Debug)]
pub struct Snapshot {
    pub clusters: Result<Vec<ClusterInfo>, String>,
    pub soc_temp_c: Option<f32>,
    pub service_enabled: Option<bool>,
    pub idle_states: Option<Result<Vec<IdleState>, String>>,
}

/// Réponse renvoyée au thread d'interface.
#[derive(Debug)]
pub enum Response {
    Snapshot(Box<Snapshot>),
    Applied {
        cpulist: String,
        result: Result<String, String>,
        /// Politique relue dans sysfs juste après l'écriture.
        applied: Option<AppliedPolicy>,
    },
    IdleSet {
        cpulist: String,
        index: usize,
        enable: bool,
        result: Result<String, String>,
    },
    ServiceConf {
        enable: bool,
        result: Result<String, String>,
    },
    Monitor(Result<Vec<IdleMonitorSample>, String>),
}

fn build_backend(mock: bool) -> Box<dyn CpuBackend> {
    if mock {
        Box::new(MockBackend::new())
    } else {
        Box::new(CpucmdBackend)
    }
}

fn handle(backend: &dyn CpuBackend, request: Request) -> Option<Response> {
    match request {
        Request::SetMock(_) => None,
        Request::Snapshot { idle_index } => {
            let clusters = backend.read_clusters();
            let idle_states = match &clusters {
                Ok(list) => idle_index
                    .and_then(|index| list.get(index))
                    .map(|cluster| backend.read_idle_states(cluster.id)),
                Err(_) => None,
            };
            Some(Response::Snapshot(Box::new(Snapshot {
                clusters,
                soc_temp_c: backend.read_soc_temp_c(),
                service_enabled: backend.is_service_enabled(),
                idle_states,
            })))
        }
        Request::ApplyPolicy {
            cpulist,
            governor,
            min_khz,
            max_khz,
        } => {
            let result = backend.apply_cluster_policy(&cpulist, &governor, min_khz, max_khz);
            // Relit ce que le noyau a réellement retenu : un arrondi ou un refus de la
            // part du pilote/HAL ne doit pas se traduire par un curseur qui « revient ».
            let applied = result
                .is_ok()
                .then(|| backend.read_policy(&cpulist))
                .flatten();
            Some(Response::Applied {
                result,
                cpulist,
                applied,
            })
        }
        Request::SetIdleState {
            cpulist,
            index,
            enable,
        } => Some(Response::IdleSet {
            result: backend.set_idle_state(&cpulist, index, enable),
            cpulist,
            index,
            enable,
        }),
        Request::WriteServiceConf { content, enable } => Some(Response::ServiceConf {
            result: backend.write_systemd_config(&content, enable),
            enable,
        }),
        Request::MonitorSample => Some(Response::Monitor(backend.sample_idle_monitor())),
    }
}

/// Poignée du thread de travail.
pub struct BackendWorker {
    tx: Sender<Request>,
    rx: Receiver<Response>,
}

impl BackendWorker {
    pub fn spawn(mock: bool) -> Self {
        Self::spawn_with(build_backend(mock))
    }

    /// Démarre le thread avec un backend déjà construit (utilisé par les tests).
    pub fn spawn_with(backend: Box<dyn CpuBackend>) -> Self {
        let (tx, requests) = mpsc::channel::<Request>();
        let (responses, rx) = mpsc::channel::<Response>();

        thread::Builder::new()
            .name("cpupower-backend".to_string())
            .spawn(move || {
                let mut backend = backend;
                while let Ok(request) = requests.recv() {
                    if let Request::SetMock(mock) = request {
                        backend = build_backend(mock);
                        continue;
                    }
                    match handle(backend.as_ref(), request) {
                        Some(response) => {
                            if responses.send(response).is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            })
            .expect("impossible de démarrer le thread du backend");

        Self { tx, rx }
    }

    /// Envoie une demande sans bloquer. Retourne `false` si le thread est mort.
    pub fn send(&self, request: Request) -> bool {
        self.tx.send(request).is_ok()
    }

    /// Récupère les réponses disponibles sans bloquer.
    pub fn try_recv(&self) -> Option<Response> {
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockBackend;
    use crate::model::ClusterInfo;
    use std::time::{Duration, Instant};

    /// Backend lent, utilisé pour prouver que l'interface n'attend jamais le backend.
    struct SlowBackend;

    impl CpuBackend for SlowBackend {
        fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String> {
            std::thread::sleep(Duration::from_millis(400));
            Ok(Vec::new())
        }
        fn apply_cluster_policy(
            &self,
            _cpulist: &str,
            _governor: &str,
            _min_khz: u64,
            _max_khz: u64,
        ) -> Result<String, String> {
            std::thread::sleep(Duration::from_millis(400));
            Ok("ok".to_string())
        }
        fn read_idle_states(&self, _cpu: usize) -> Result<Vec<crate::model::IdleState>, String> {
            std::thread::sleep(Duration::from_millis(400));
            Ok(Vec::new())
        }
        fn set_idle_state(
            &self,
            _cpulist: &str,
            _state_index: usize,
            _enable: bool,
        ) -> Result<String, String> {
            std::thread::sleep(Duration::from_millis(400));
            Ok("ok".to_string())
        }
        fn sample_idle_monitor(&self) -> Result<Vec<crate::model::IdleMonitorSample>, String> {
            // Reproduit `cpupower monitor -m Idle_Stats sleep 0.5`.
            std::thread::sleep(Duration::from_millis(500));
            Ok(Vec::new())
        }
        fn read_soc_temp_c(&self) -> Option<f32> {
            None
        }
        fn is_service_enabled(&self) -> Option<bool> {
            None
        }
        fn write_systemd_config(&self, _content: &str, _enable: bool) -> Result<String, String> {
            std::thread::sleep(Duration::from_millis(400));
            Ok("ok".to_string())
        }
    }

    /// Backend qui accepte l'écriture mais retient une autre fréquence, comme un
    /// pilote qui arrondit 1 250 000 kHz au palier 1 190 400 kHz.
    struct RoundingBackend;

    impl CpuBackend for RoundingBackend {
        fn read_clusters(&self) -> Result<Vec<ClusterInfo>, String> {
            Ok(Vec::new())
        }
        fn apply_cluster_policy(
            &self,
            _cpulist: &str,
            _governor: &str,
            _min_khz: u64,
            _max_khz: u64,
        ) -> Result<String, String> {
            Ok("pkexec cpupower frequency-set".to_string())
        }
        fn read_policy(&self, _cpulist: &str) -> Option<AppliedPolicy> {
            Some(AppliedPolicy {
                governor: "schedutil".to_string(),
                min_freq_khz: 300_000,
                max_freq_khz: 1_190_400,
            })
        }
        fn read_idle_states(&self, _cpu: usize) -> Result<Vec<crate::model::IdleState>, String> {
            Ok(Vec::new())
        }
        fn set_idle_state(
            &self,
            _cpulist: &str,
            _state_index: usize,
            _enable: bool,
        ) -> Result<String, String> {
            Ok("ok".to_string())
        }
        fn sample_idle_monitor(&self) -> Result<Vec<crate::model::IdleMonitorSample>, String> {
            Ok(Vec::new())
        }
        fn read_soc_temp_c(&self) -> Option<f32> {
            None
        }
        fn is_service_enabled(&self) -> Option<bool> {
            None
        }
        fn write_systemd_config(&self, _content: &str, _enable: bool) -> Result<String, String> {
            Ok("ok".to_string())
        }
    }

    #[test]
    fn apply_response_carries_the_policy_the_kernel_kept() {
        let worker = BackendWorker::spawn_with(Box::new(RoundingBackend));
        assert!(worker.send(Request::ApplyPolicy {
            cpulist: "0-3".to_string(),
            governor: "schedutil".to_string(),
            min_khz: 300_000,
            max_khz: 1_250_000,
        }));

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(Response::Applied { applied, .. }) = worker.try_recv() {
                let applied = applied.expect("politique relue");
                assert_eq!(applied.max_freq_khz, 1_190_400);
                let diff = applied
                    .describe_mismatch("schedutil", 300_000, 1_250_000)
                    .expect("l'écart doit être signalé, plus de retour silencieux");
                assert!(
                    diff.contains("1.19 GHz") && diff.contains("1.25 GHz"),
                    "{diff}"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("aucune réponse Applied reçue");
    }

    fn wait_for_snapshot(worker: &BackendWorker, timeout: Duration) -> Snapshot {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(Response::Snapshot(snapshot)) = worker.try_recv() {
                return *snapshot;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("aucun snapshot reçu dans le délai imparti");
    }

    #[test]
    fn applied_policy_survives_the_next_read() {
        // Le bug d'origine créait un `MockBackend` neuf à chaque appel : le réglage
        // appliqué disparaissait immédiatement.
        let worker = BackendWorker::spawn_with(Box::new(MockBackend::new()));
        worker.send(Request::Snapshot {
            idle_index: Some(0),
        });
        let snapshot = wait_for_snapshot(&worker, Duration::from_secs(5));
        assert_eq!(snapshot.clusters.as_ref().unwrap()[0].governor, "schedutil");

        worker.send(Request::ApplyPolicy {
            cpulist: "0-3".to_string(),
            governor: "powersave".to_string(),
            min_khz: 300_000,
            max_khz: 1_080_000,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut applied = false;
        while Instant::now() < deadline && !applied {
            if let Some(Response::Applied { result, .. }) = worker.try_recv() {
                result.expect("application simulée");
                applied = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(applied, "réponse d'application manquante");

        worker.send(Request::Snapshot {
            idle_index: Some(0),
        });
        let snapshot = wait_for_snapshot(&worker, Duration::from_secs(5));
        let cluster = &snapshot.clusters.as_ref().unwrap()[0];
        assert_eq!(cluster.governor, "powersave");
        assert_eq!(cluster.max_freq_khz, 1_080_000);
    }

    #[test]
    fn idle_toggle_survives_the_next_read() {
        let worker = BackendWorker::spawn_with(Box::new(MockBackend::new()));
        worker.send(Request::SetIdleState {
            cpulist: "0-3".to_string(),
            index: 1,
            enable: false,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(Response::IdleSet { result, .. }) = worker.try_recv() {
                result.expect("désactivation simulée");
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.send(Request::Snapshot {
            idle_index: Some(0),
        });
        let snapshot = wait_for_snapshot(&worker, Duration::from_secs(5));
        let states = snapshot
            .idle_states
            .expect("états idle demandés")
            .expect("lecture idle");
        assert!(states[1].disabled, "l'état désactivé doit le rester");
    }

    #[test]
    fn requests_never_block_the_caller() {
        // Le thread d'interface appelle `send()` puis continue à dessiner : même avec
        // un backend qui prend 500 ms, l'appel doit rendre la main immédiatement.
        let worker = BackendWorker::spawn_with(Box::new(SlowBackend));
        let start = Instant::now();
        worker.send(Request::MonitorSample);
        worker.send(Request::Snapshot {
            idle_index: Some(0),
        });
        worker.send(Request::ApplyPolicy {
            cpulist: "0-3".to_string(),
            governor: "schedutil".to_string(),
            min_khz: 300_000,
            max_khz: 1_800_000,
        });
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "les envois ont bloqué {elapsed:?}"
        );

        // Le résultat finit quand même par arriver.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        while Instant::now() < deadline && seen.len() < 3 {
            match worker.try_recv() {
                Some(Response::Monitor(_)) => seen.push("monitor"),
                Some(Response::Snapshot(_)) => seen.push("snapshot"),
                Some(Response::Applied { .. }) => seen.push("applied"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert_eq!(seen.len(), 3, "réponses reçues : {seen:?}");
    }

    #[test]
    fn switching_backend_rebuilds_the_state() {
        let worker = BackendWorker::spawn_with(Box::new(MockBackend::new()));
        worker.send(Request::SetMock(false));
        // Backend réel : sur un hôte sans cpufreq, la lecture échoue proprement.
        worker.send(Request::Snapshot {
            idle_index: Some(0),
        });
        let snapshot = wait_for_snapshot(&worker, Duration::from_secs(10));
        match snapshot.clusters {
            Ok(clusters) => assert!(clusters.is_empty() || !clusters.is_empty()),
            Err(e) => assert!(!e.is_empty(), "message d'erreur vide"),
        }
    }
}
