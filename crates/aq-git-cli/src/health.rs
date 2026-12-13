use super::*;
use std::{
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub(super) struct HealthMonitor {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}
impl HealthMonitor {
    pub(super) fn start(service: Arc<RepositoryService>) -> CliResult<Self> {
        let (stop, wait) = mpsc::channel();
        // A datagram receiver owned by the supervisor can route alerts to its
        // attention/paging channel. Never launch an unbounded notification child.
        let alert_socket = std::env::var_os("AQ_GIT_ALERT_SOCKET").map(PathBuf::from);
        let thread = std::thread::Builder::new().name("aq-git-health".into()).spawn(move || {
            let mut alerts = Alerts::default();
            loop {
                let health = service.health();
                if health["status"] != "healthy" {
                    eprintln!("{}", json!({"event":"service_health","health":health}));
                }
                if let Some(event) = alerts.observe(Instant::now(), health) {
                    // Always emit a critical structured event, even when delivery
                    // to the configured supervisor socket fails.
                    eprintln!("{event}");
                    if let Some(path) = &alert_socket
                        && let Err(error) = notify(path, &event)
                    {
                        eprintln!("{}", json!({"event":"service_health_alert_delivery_failed","error":error.to_string()}));
                    }
                }
                if wait.recv_timeout(Duration::from_secs(30)) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        })?;
        Ok(Self { stop, thread })
    }
    pub(super) fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}
#[derive(Default)]
struct Alerts {
    since: Option<Instant>,
    last_alert: Option<Instant>,
}
impl Alerts {
    fn observe(&mut self, now: Instant, health: serde_json::Value) -> Option<serde_json::Value> {
        if health["status"] == "healthy" {
            let recovered = self.last_alert.is_some();
            self.since = None;
            self.last_alert = None;
            return recovered.then(|| json!({"event":"service_health_recovered","health":health}));
        }
        // Warn at 80%, page after 60s of spawn failure, exhaustion, or pressure.
        // Unknown telemetry is also actionable rather than silently healthy.
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < Duration::from_secs(60)
            || self
                .last_alert
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(300))
        {
            return None;
        }
        self.last_alert = Some(now);
        Some(
            json!({"event":"service_health_alert","severity":"critical","attention_required":true,
            "unhealthy_seconds":now.duration_since(since).as_secs(),"health":health}),
        )
    }
}
fn notify(path: &std::path::Path, event: &serde_json::Value) -> std::io::Result<()> {
    let socket = std::os::unix::net::UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    socket.send_to(event.to_string().as_bytes(), path)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sustained_unhealthy_notifies_supervisor_repeats_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts.sock");
        let receiver = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let start = Instant::now();
        let mut alerts = Alerts::default();
        let bad = json!({"status":"unhealthy","git_error_code":"git_spawn"});
        assert!(alerts.observe(start, bad.clone()).is_none());
        assert!(
            alerts
                .observe(start + Duration::from_secs(59), bad.clone())
                .is_none()
        );
        let event = alerts
            .observe(start + Duration::from_secs(60), bad.clone())
            .unwrap();
        notify(&path, &event).unwrap();
        let mut buffer = [0u8; 4096];
        let count = receiver.recv(&mut buffer).unwrap();
        let delivered: serde_json::Value = serde_json::from_slice(&buffer[..count]).unwrap();
        assert_eq!(delivered["attention_required"], true);
        assert_eq!(delivered["health"]["git_error_code"], "git_spawn");
        assert!(
            alerts
                .observe(start + Duration::from_secs(359), bad.clone())
                .is_none()
        );
        assert!(
            alerts
                .observe(start + Duration::from_secs(360), bad.clone())
                .is_some()
        );
        assert_eq!(
            alerts
                .observe(
                    start + Duration::from_secs(361),
                    json!({"status":"healthy"})
                )
                .unwrap()["event"],
            "service_health_recovered"
        );
        assert!(
            alerts
                .observe(start + Duration::from_secs(362), bad)
                .is_none()
        );
        assert!(notify(&dir.path().join("absent"), &event).is_err());
    }
    #[test]
    fn transient_failure_does_not_page_and_pressure_does() {
        let start = Instant::now();
        let mut alerts = Alerts::default();
        assert!(
            alerts
                .observe(start, json!({"status":"unhealthy"}))
                .is_none()
        );
        assert!(
            alerts
                .observe(start + Duration::from_secs(30), json!({"status":"healthy"}))
                .is_none()
        );
        assert!(
            alerts
                .observe(start + Duration::from_secs(60), json!({"status":"warning"}))
                .is_none()
        );
        assert!(
            alerts
                .observe(
                    start + Duration::from_secs(120),
                    json!({"status":"warning"})
                )
                .is_some()
        );
    }
}
