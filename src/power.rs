//! Process placement: lowest-frequency CPU cluster (found from cpufreq, not hard-coded),
//! nice, and an oom_score_adj below apps (but not -1000).

use crate::config::Config;

/// CPUs whose cpuinfo_max_freq is the lowest of all (SM8550: cpu0-2, Cortex-A510).
pub fn little_cores() -> Vec<usize> {
    let mut freqs = Vec::new();
    for cpu in 0..64 {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}");
        if !std::path::Path::new(&base).exists() {
            break;
        }
        if let Ok(s) = std::fs::read_to_string(format!("{base}/cpufreq/cpuinfo_max_freq")) {
            if let Ok(f) = s.trim().parse::<u64>() {
                freqs.push((cpu, f));
            }
        }
    }
    let Some(min) = freqs.iter().map(|&(_, f)| f).min() else {
        return Vec::new();
    };
    let little: Vec<usize> = freqs
        .iter()
        .filter(|&&(_, f)| f == min)
        .map(|&(c, _)| c)
        .collect();
    // all cores equal (VMs, test hosts): no point restricting
    if little.len() == freqs.len() {
        Vec::new()
    } else {
        little
    }
}

/// When the daemon is spawned by `su -c recctl start` from an app (fallback when service.sh's
/// copy died), it inherits the app's cgroup (uid_X/pid_Y): ActivityManager would freeze it with
/// the app and kill it with the app's process group. Move to the root cgroup (v2) instead.
pub fn leave_app_cgroup() -> Option<String> {
    let cg = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = cg.lines().find(|l| l.starts_with("0::"))?;
    if !line.contains("/uid_") {
        return None;
    }
    let pid = std::process::id().to_string();
    let r = std::fs::write("/sys/fs/cgroup/cgroup.procs", &pid);
    Some(match r {
        Ok(()) => format!("left app cgroup {}", &line[3..]),
        Err(e) => format!("could not leave app cgroup {}: {e}", &line[3..]),
    })
}

/// Applies CPU / NICE / oom_score_adj to the calling thread before any other thread exists, so
/// every thread inherits them. Returns a summary for the log.
pub fn apply(cfg: &Config) -> String {
    let mut out = Vec::new();
    if cfg.text("CPU") == "little" {
        let cores = little_cores();
        if cores.is_empty() {
            out.push("cpu=all (no slower cluster found)".to_string());
        } else {
            match crate::sys::set_affinity(&cores) {
                Ok(()) => out.push(format!("cpu={cores:?}")),
                Err(e) => out.push(format!("cpu affinity failed: {e}")),
            }
        }
    }
    let nice = cfg.int("NICE") as i32;
    match crate::sys::set_nice(nice) {
        Ok(()) => out.push(format!("nice={nice}")),
        Err(e) => out.push(format!("nice failed: {e}")),
    }
    match std::fs::write("/proc/self/oom_score_adj", "-300") {
        Ok(()) => out.push("oom_score_adj=-300".into()),
        Err(e) => out.push(format!("oom_score_adj: {e}")),
    }
    out.join(" ")
}
