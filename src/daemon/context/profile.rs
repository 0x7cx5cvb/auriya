use super::DaemonContext;
use crate::core::profile::ProfileMode;
use crate::core::stats::FpsStats;
use anyhow::{Result, anyhow};
use std::collections::BTreeSet;

impl DaemonContext {
    /// Apply profile mode with concurrency protection.
    ///
    /// The selection is committed to `active_mode` before the hardware pass so
    /// a single missing sysfs node or failing actuator can never leave the
    /// daemon stuck on the previous profile (for example Powersave). The mode
    /// is also persisted to `settings.toml` so a restart keeps the user's
    /// realtime choice.
    pub fn set_profile(&self, mode: ProfileMode) -> Result<String> {
        let _profile_guard = self
            .profile_lock
            .lock()
            .map_err(|_| anyhow!("profile lock poisoned"))?;
        let gov_guard = self.balance_governor.read();
        let balance_gov = gov_guard
            .as_deref()
            .map(|s| s.as_str())
            .unwrap_or("schedutil");

        // Commit the mode first: the user's realtime selection must stick even
        // when one of the hardware actuators is unavailable on this device.
        if let Ok(mut m) = self.active_mode.write() {
            *m = mode;
        }
        if let Err(e) = crate::core::config::persist_default_mode(mode) {
            tracing::warn!(
                target: "auriya::ipc",
                "Failed to persist profile {mode:?}: {e:#}"
            );
        }

        let r = match mode {
            ProfileMode::Performance => crate::core::profile::apply_performance(),
            ProfileMode::Balance => crate::core::profile::apply_balance(balance_gov),
            ProfileMode::Powersave => crate::core::profile::apply_powersave(),
            ProfileMode::Fast => crate::core::profile::apply_fast(),
        };
        match r {
            Ok(()) => Ok(format!("OK SET_PROFILE {mode:?}\n")),
            Err(e) => {
                // active_mode is already updated, and the next daemon tick
                // re-applies it via apply_default_profile. Return OK so callers
                // (app/CLI) don't revert their optimistic selection.
                tracing::error!(
                    target: "auriya::ipc",
                    ?e,
                    "SET_PROFILE {mode:?} committed with hardware errors"
                );
                Ok(format!("OK SET_PROFILE {mode:?}\n"))
            }
        }
    }

    /// Set target FPS on FAS controller if active.
    pub async fn set_fps(&self, fps: u32) {
        if let Some(fas) = &self.fas_controller
            && let Ok(mut guard) =
                tokio::time::timeout(std::time::Duration::from_millis(50), fas.lock()).await
        {
            guard.set_target_fps(fps);
        }
    }

    /// Get current target FPS from FAS controller (or 60 default).
    pub async fn get_fps(&self) -> u32 {
        if let Some(fas) = &self.fas_controller
            && let Ok(guard) =
                tokio::time::timeout(std::time::Duration::from_millis(50), fas.lock()).await
        {
            return guard.get_target_fps();
        }
        60
    }

    /// Drain pending eBPF frames and compute windowed FPS stats from FAS controller.
    pub async fn get_fps_stats_windowed(&self, window_ms: u64) -> Option<FpsStats> {
        let fas = self.fas_controller.as_ref()?;
        let mut guard = match fas.try_lock() {
            Ok(g) => g,
            Err(_) => tokio::time::timeout(std::time::Duration::from_millis(50), fas.lock())
                .await
                .ok()?,
        };
        guard.drain_ebpf_only();
        Some(guard.fps_stats_windowed(window_ms))
    }

    /// Retrieve FPS window stats from FAS controller using default 500 ms window.
    pub async fn get_fps_stats(&self) -> Option<FpsStats> {
        self.get_fps_stats_windowed(500).await
    }

    /// Get current measured and target FPS formatted response.
    pub async fn get_fps_response(&self) -> String {
        let target = self.get_fps().await;
        let is_monitored = self
            .current_state
            .read()
            .ok()
            .map(|s| s.pkg.is_some())
            .unwrap_or(false);
        let measured = if is_monitored {
            self.current_state
                .read()
                .ok()
                .and_then(|s| s.fps)
                .or_else(|| {
                    crate::core::fps::SysfsFpsReader::new()
                        .read()
                        .map(|r| r.fps)
                })
        } else {
            None
        };
        match measured {
            Some(m) => format!("FPS={m:.1} TARGET={target}\n"),
            None => format!("FPS=0 TARGET={target}\n"),
        }
    }

    /// Get display supported refresh rates formatted as JSON array.
    pub fn get_supported_rates(&self) -> String {
        let rates: Vec<u32> = self
            .supported_modes
            .iter()
            .map(|m| m.fps.round() as u32)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        serde_json::to_string(&rates)
            .map(|json| format!("{json}\n"))
            .unwrap_or_else(|e| format!("ERR JSON {e:?}\n"))
    }
}
