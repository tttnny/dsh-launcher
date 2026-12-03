use crate::{
    config::{HostState, HostStatus},
    remote::ConnectionTest,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard};

const HEALTHY_INTERVAL: Duration = Duration::from_secs(60);
const RETRY_DELAYS: [u64; 6] = [5, 10, 20, 40, 80, 120];

#[derive(Default)]
pub(crate) struct Connections(Mutex<HashMap<String, Connection>>);

#[derive(Default)]
struct Connection {
    status: Option<HostStatus>,
    next_check: Option<Instant>,
    failures: usize,
    gate: Arc<AsyncMutex<()>>,
    probe: Option<Arc<Probe>>,
}

pub(crate) struct Probe {
    pub gate: Arc<AsyncMutex<()>>,
    pub result: OnceCell<Result<ConnectionTest, String>>,
}

impl Connections {
    pub fn status(&self, id: &str) -> Option<HostStatus> {
        self.0.lock().unwrap().get(id)?.status.clone()
    }

    pub fn observe(&self, id: &str, status: HostStatus) {
        let mut connections = self.0.lock().unwrap();
        let entry = connections.entry(id.to_owned()).or_default();
        entry.observe(status, Instant::now());
    }

    pub fn forget(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }

    pub fn resume(&self, id: &str) {
        let mut connections = self.0.lock().unwrap();
        let entry = connections.entry(id.to_owned()).or_default();
        entry.failures = 0;
        entry.next_check = None;
        entry.status = Some(HostStatus::connecting());
    }

    pub fn due(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .is_none_or(|entry| entry.due(Instant::now()))
    }

    pub fn begin(&self, id: &str, immediate: bool) -> Option<Arc<Probe>> {
        let mut connections = self.0.lock().unwrap();
        let entry = connections.entry(id.to_owned()).or_default();
        if !immediate && !entry.due(Instant::now()) {
            return None;
        }
        Some(
            entry
                .probe
                .get_or_insert_with(|| {
                    Arc::new(Probe {
                        gate: entry.gate.clone(),
                        result: OnceCell::new(),
                    })
                })
                .clone(),
        )
    }

    pub fn is_current(&self, id: &str, probe: &Arc<Probe>) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .and_then(|entry| entry.probe.as_ref())
            .is_some_and(|active| Arc::ptr_eq(active, probe))
    }

    pub fn finish(&self, id: &str, probe: &Arc<Probe>) {
        let mut connections = self.0.lock().unwrap();
        if let Some(entry) = connections.get_mut(id) {
            if entry
                .probe
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, probe))
            {
                entry.probe = None;
            }
        }
    }

    pub fn monitor(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        let mut connections = self.0.lock().unwrap();
        let entry = connections.entry(id.to_owned()).or_default();
        if entry.probe.is_some()
            || entry
                .status
                .as_ref()
                .is_some_and(|status| status.state == HostState::Unreachable)
        {
            return None;
        }
        entry.gate.clone().try_lock_owned().ok()
    }
}

impl Connection {
    fn due(&self, now: Instant) -> bool {
        self.probe.is_none() && self.next_check.is_none_or(|next| now >= next)
    }

    fn observe(&mut self, status: HostStatus, now: Instant) {
        let delay = match status.state {
            HostState::Reachable => {
                self.failures = 0;
                HEALTHY_INTERVAL
            }
            HostState::Unreachable => {
                let index = self.failures.min(RETRY_DELAYS.len() - 1);
                self.failures = index + 1;
                Duration::from_secs(RETRY_DELAYS[index])
            }
            HostState::Connecting => {
                self.status = Some(status);
                return;
            }
        };
        self.next_check = Some(now + delay);
        self.status = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_extend_the_delay_and_success_resets_it() {
        let mut entry = Connection::default();
        let now = Instant::now();
        for delay in [5, 10, 20, 40, 80, 120, 120] {
            entry.observe(HostStatus::unreachable("offline"), now);
            assert!(!entry.due(now + Duration::from_secs(delay - 1)));
            assert!(entry.due(now + Duration::from_secs(delay)));
        }
        entry.observe(HostStatus::reachable(), now);
        entry.observe(HostStatus::unreachable("offline again"), now);
        assert!(entry.due(now + Duration::from_secs(5)));
    }

    #[test]
    fn concurrent_requests_share_the_probe_and_background_checks_wait() {
        let hosts = Connections::default();
        let probe = hosts.begin("host-a", false).unwrap();
        assert!(Arc::ptr_eq(&probe, &hosts.begin("host-a", true).unwrap()));
        assert!(hosts.begin("host-a", false).is_none());
        assert!(hosts.monitor("host-a").is_none());
        assert!(hosts.monitor("host-b").is_some());
        hosts.finish("host-a", &probe);
        assert!(hosts.monitor("host-a").is_some());
    }
}
