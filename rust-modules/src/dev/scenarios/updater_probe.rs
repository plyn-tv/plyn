//! Boot probe for the updater launcher (`updater=probe` / `updater=probe:<app_id>` trigger).
//!
//! Calls `plx_os::tv::updater::open_attempt()` once after [`LEAD_IN`] on its own worker and logs
//! `updater-probe: <Opened> in <ms>ms reply=<raw>`. Trigger values of `"absent"` leave boot probing
//! inactive so an interactive menu test can exercise the absent-app fallback cleanly. Compiled only
//! with `devtriggers`.

use std::time::{Duration, Instant};

/// Boot settle time before invoking SAM launch, so the window is already up.
const LEAD_IN: Duration = Duration::from_secs(6);

fn should_probe(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "probe"
        || trimmed
            .strip_prefix("probe:")
            .is_some_and(|id| !id.trim().is_empty())
}

/// Called once from `app::boot`. A no-op unless the `updater` trigger requests a boot probe.
pub(crate) fn arm_at_boot() {
    let Some(_raw) = plx_base::devtrig::read("updater").filter(|v| should_probe(v)) else {
        return;
    };
    plx_base::eventlog::log("updater-probe armed");
    if plx_base::task::spawn("updater-probe", run).is_none() {
        plx_base::eventlog::log("updater-probe IGNORED — the worker thread could not start");
    }
}

fn run() {
    std::thread::sleep(LEAD_IN);
    let started = Instant::now();
    let attempt = plx_os::tv::updater::open_attempt();
    let ms = started.elapsed().as_millis();
    plx_base::eventlog::log(&plx_os::tv::updater::probe_line(ms, &attempt));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_probe_recognizes_probe_and_custom_id_only() {
        assert!(should_probe("probe"));
        assert!(should_probe(" probe \n"));
        assert!(should_probe("probe:com.example.absent"));
        assert!(!should_probe("absent"));
        assert!(!should_probe("probe:"));
        assert!(!should_probe("probe:   "));
        assert!(!should_probe(""));
    }
}
