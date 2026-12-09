use std::path::Path;
use std::process::Command;

/// The init system that is currently running on this machine.
///
/// loginrs is init-agnostic: it detects which init system is in charge and
/// takes the matching code path for things like rebooting, powering off and
/// registering a login session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitSystem {
    /// systemd (Arch, Fedora, Debian/Ubuntu with systemd, ...)
    Systemd,
    /// OpenRC (Gentoo, ...)
    Openrc,
    /// runit (Void Linux, ...)
    Runit,
    /// Classic SysV init, or anything we could not identify.
    Sysv,
}

impl InitSystem {
    /// Detect the running init system using well-known filesystem markers.
    ///
    /// Detection is best-effort and never fails: if nothing matches we fall
    /// back to [`InitSystem::Sysv`], whose command paths are the most portable.
    pub fn detect() -> InitSystem {
        // systemd is running as PID 1 while /run/systemd/system exists.
        if Path::new("/run/systemd/system").exists() {
            return InitSystem::Systemd;
        }
        // OpenRC: /run/openrc (runtime) or /etc/runlevels (config).
        if Path::new("/run/openrc").exists() || Path::new("/etc/runlevels").exists() {
            return InitSystem::Openrc;
        }
        // runit: /run/runit (runtime) or /etc/runit (config).
        if Path::new("/run/runit").exists() || Path::new("/etc/runit").exists() {
            return InitSystem::Runit;
        }
        InitSystem::Sysv
    }

    /// Human readable name, useful for logging and the issue file.
    pub fn name(&self) -> &'static str {
        match self {
            InitSystem::Systemd => "systemd",
            InitSystem::Openrc => "openrc",
            InitSystem::Runit => "runit",
            InitSystem::Sysv => "sysv",
        }
    }

    /// Whether this init system registers login sessions through PAM
    /// (i.e. `pam_systemd` is expected to be part of the PAM stack).
    pub fn uses_pam_sessions(&self) -> bool {
        matches!(self, InitSystem::Systemd)
    }

    /// Ordered list of (program, args) candidates to reboot the machine.
    ///
    /// Each init system has its own idiomatic tool; the list is tried in
    /// order and the first one that can be executed wins.
    pub fn reboot_commands(&self) -> Vec<(&'static str, Vec<&'static str>)> {
        match self {
            InitSystem::Systemd => vec![
                ("systemctl", vec!["reboot"]),
                ("reboot", vec![]),
            ],
            InitSystem::Openrc => vec![
                ("reboot", vec![]),
                ("shutdown", vec!["-r", "now"]),
            ],
            InitSystem::Runit => vec![
                ("reboot", vec![]),
                ("shutdown", vec!["-r", "now"]),
            ],
            // SysV / unknown: use the util-linux tools that exist everywhere.
            InitSystem::Sysv => vec![
                ("reboot", vec![]),
                ("shutdown", vec!["-r", "now"]),
            ],
        }
    }

    /// Ordered list of (program, args) candidates to power the machine off.
    pub fn poweroff_commands(&self) -> Vec<(&'static str, Vec<&'static str>)> {
        match self {
            InitSystem::Systemd => vec![
                ("systemctl", vec!["poweroff"]),
                ("shutdown", vec!["--poweroff"]),
                ("poweroff", vec![]),
            ],
            InitSystem::Openrc => vec![
                ("poweroff", vec![]),
                ("shutdown", vec!["-h", "now"]),
            ],
            InitSystem::Runit => vec![
                ("poweroff", vec![]),
                ("shutdown", vec!["-h", "now"]),
            ],
            // SysV / unknown.
            InitSystem::Sysv => vec![
                ("poweroff", vec![]),
                ("shutdown", vec!["-h", "now"]),
            ],
        }
    }
}

/// Try each (program, args) candidate in order and return `true` as soon as
/// one of them can be spawned successfully.
///
/// Spawning (not waiting) is intentional: reboot/poweroff commands terminate
/// the system and never return, so waiting for them would hang loginrs.
pub fn run_first_spawnable(candidates: &[(String, Vec<String>)]) -> bool {
    for (bin, args) in candidates {
        match Command::new(bin).args(args).spawn() {
            Ok(_) => return true,
            Err(e) => {
                eprintln!("Failed to start {} ({})", bin, e);
            }
        }
    }
    false
}

/// Convenience wrapper: reboot using the detected init system.
pub fn reboot(init: InitSystem) -> bool {
    let candidates: Vec<(String, Vec<String>)> = init
        .reboot_commands()
        .into_iter()
        .map(|(b, a)| (b.to_string(), a.into_iter().map(|s| s.to_string()).collect()))
        .collect();
    run_first_spawnable(&candidates)
}

/// Convenience wrapper: power off using the detected init system.
pub fn poweroff(init: InitSystem) -> bool {
    let candidates: Vec<(String, Vec<String>)> = init
        .poweroff_commands()
        .into_iter()
        .map(|(b, a)| (b.to_string(), a.into_iter().map(|s| s.to_string()).collect()))
        .collect();
    run_first_spawnable(&candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_returns_a_known_init_system() {
        // Whatever the host is running, detection must yield a valid variant.
        let init = InitSystem::detect();
        assert!(!init.name().is_empty());
    }

    #[test]
    fn every_init_system_has_reboot_and_poweroff_commands() {
        for init in [
            InitSystem::Systemd,
            InitSystem::Openrc,
            InitSystem::Runit,
            InitSystem::Sysv,
        ] {
            assert!(!init.reboot_commands().is_empty(), "{:?} has no reboot command", init);
            assert!(!init.poweroff_commands().is_empty(), "{:?} has no poweroff command", init);
            // Every candidate must name a non-empty program.
            for (bin, _) in init.reboot_commands().iter().chain(init.poweroff_commands().iter()) {
                assert!(!bin.is_empty());
            }
        }
    }

    #[test]
    fn systemd_uses_pam_sessions_others_do_not() {
        assert!(InitSystem::Systemd.uses_pam_sessions());
        assert!(!InitSystem::Openrc.uses_pam_sessions());
        assert!(!InitSystem::Runit.uses_pam_sessions());
        assert!(!InitSystem::Sysv.uses_pam_sessions());
    }
}
