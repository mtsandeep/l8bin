use sysinfo::Disks;

/// Returns (disk_free, disk_total).
///
/// Linux (including containers): root `/` via overlay2 reflects host disk.
/// Windows: picks the largest disk (the physical one).
pub fn disk_space() -> (u64, u64) {
    let disks = Disks::new_with_refreshed_list();

    #[cfg(target_os = "windows")]
    {
        match disks.iter().max_by_key(|d| d.total_space()) {
            Some(d) => (d.available_space(), d.total_space()),
            None => (0, 0),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        match disks.iter().find(|d| d.mount_point() == std::path::Path::new("/")) {
            Some(d) => (d.available_space(), d.total_space()),
            None => match disks.iter().max_by_key(|d| d.total_space()) {
                Some(d) => (d.available_space(), d.total_space()),
                None => (0, 0),
            },
        }
    }
}

/// Wait for Ctrl+C, or SIGTERM on Unix, so a container stop shuts the process down.
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = sigterm.recv() => {},
            },
            Err(e) => {
                tracing::warn!(error = %e, "failed to install the SIGTERM handler; only Ctrl+C will stop this process");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
