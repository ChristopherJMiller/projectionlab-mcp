//! Cleaning up Firefox processes left behind by an earlier server.
//!
//! MCP clients may SIGKILL the server, which leaves its headless Firefox (and
//! GeckoDriver) running. That Firefox keeps the profile locked, so the next one
//! hangs at startup. Callers must hold the profile lock (see
//! `browser::ProfileLock`) first, so anything found here has no live owner.
//!
//! Uses `/proc`, so this does nothing on platforms without it.

use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Does this command line belong to a main Firefox process using `profile`?
/// Content processes are skipped: they exit with their parent.
fn is_firefox_on_profile(args: &[&str], profile: &str) -> bool {
    args.first().is_some_and(|a| a.contains("firefox"))
        && !args.contains(&"-contentproc")
        && args
            .windows(2)
            .any(|w| matches!(w[0], "-profile" | "--profile") && w[1] == profile)
}

fn cmdline(pid: i32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn firefoxes_on_profile(profile: &str) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            cmdline(*pid).is_some_and(|c| {
                is_firefox_on_profile(&c.split('\0').collect::<Vec<_>>(), profile)
            })
        })
        .collect()
}

/// The GeckoDriver that launched `pid`, if it is still its parent.
fn geckodriver_parent(pid: i32) -> Option<i32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let ppid: i32 = status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))?
        .trim()
        .parse()
        .ok()?;
    is_geckodriver(ppid).then_some(ppid)
}

fn is_geckodriver(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "geckodriver")
}

fn signal(pid: i32, sig: libc::c_int) {
    // SAFETY: kill(2) has no memory-safety preconditions; pid is a positive pid.
    unsafe {
        libc::kill(pid, sig);
    }
}

/// Send SIGTERM to every Firefox using `profile` and the GeckoDrivers that own
/// them, without waiting. Returns the Firefox pids that were signalled.
pub fn terminate_profile_users(profile: &Path) -> Vec<i32> {
    let Some(profile) = profile.to_str() else {
        return Vec::new();
    };
    let pids = firefoxes_on_profile(profile);
    let drivers: Vec<i32> = pids.iter().filter_map(|p| geckodriver_parent(*p)).collect();
    for pid in pids.iter().chain(&drivers) {
        signal(*pid, libc::SIGTERM);
    }
    pids
}

/// Stop every Firefox using `profile` and wait until they are gone, escalating
/// to SIGKILL after a few seconds. Returns how many were stopped.
pub async fn reclaim_profile(profile: &Path) -> anyhow::Result<usize> {
    let pids = terminate_profile_users(profile);
    if pids.is_empty() {
        return Ok(0);
    }
    warn!("Stopping leftover Firefox on the ProjectionLab profile (PIDs {:?})", pids);
    let profile = profile.to_str().unwrap_or_default();
    let started = Instant::now();
    let mut killed = false;
    loop {
        // Re-scan instead of reusing pids, which the OS may have recycled.
        let left = firefoxes_on_profile(profile);
        if left.is_empty() {
            info!("Leftover Firefox stopped");
            return Ok(pids.len());
        }
        if started.elapsed() > Duration::from_secs(10) {
            anyhow::bail!("Could not stop leftover Firefox (PIDs {:?}); stop it manually", left);
        }
        if !killed && started.elapsed() > Duration::from_secs(5) {
            killed = true;
            left.iter().for_each(|p| signal(*p, libc::SIGKILL));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/data/projectionlab-mcp/firefox-profile";

    #[test]
    fn matches_only_main_firefox_on_our_profile() {
        let ours = ["/nix/store/x/bin/firefox", "--marionette", "-profile", P, "-headless"];
        assert!(is_firefox_on_profile(&ours, P));
        // The user's everyday browser, another profile, a content process, and
        // unrelated programs that merely mention the profile path.
        assert!(!is_firefox_on_profile(&["/usr/bin/firefox", "--name", "firefox"], P));
        assert!(!is_firefox_on_profile(&["/usr/bin/firefox", "-profile", "/data/other"], P));
        assert!(!is_firefox_on_profile(&["/usr/bin/firefox", "-contentproc", "-profile", P], P));
        assert!(!is_firefox_on_profile(&["ls", "-profile", P], P));
        assert!(!is_firefox_on_profile(&["/usr/bin/firefox", P], P));
        assert!(!is_firefox_on_profile(&[], P));
    }

    #[tokio::test]
    async fn reclaim_without_leftovers_is_a_no_op() {
        let n = reclaim_profile(Path::new("/nonexistent/projectionlab-mcp-test")).await.unwrap();
        assert_eq!(n, 0);
    }
}
