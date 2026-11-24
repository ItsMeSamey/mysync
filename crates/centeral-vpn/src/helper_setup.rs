//! Read-only UI setup observations. Availability is not authorization or routing readiness.
#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupIssue {
    pub component: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupObservation {
    pub issues: Vec<SetupIssue>,
    pub unverified: Vec<SetupIssue>,
}

impl SetupObservation {
    /// Even true still requires ordinary system consent and a successful owned helper handshake.
    pub fn can_request_authorization(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Invoke on a blocking worker during setup refresh, not from rendering. This does not open a
/// VPN, launch an executable, request consent, or write configuration. The helper independently
/// validates all prerequisites again, because these observations are inherently advisory.
pub fn inspect_installed_setup() -> SetupObservation {
    let mut issues = Vec::new();
    let mut unverified = Vec::new();
    for (name, path, executable) in [
        ("VPN helper", "/usr/libexec/centeral-vpn-helper", true),
        ("System authorization", "/usr/bin/pkexec", true),
        (
            "VPN authorization policy",
            "/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn.policy",
            false,
        ),
        (
            "VPN administrator configuration",
            "/etc/centeral/vpn-helper.json",
            false,
        ),
    ] {
        if let Err(error) = trusted_file(Path::new(path), executable) {
            let issue = SetupIssue {
                component: name,
                detail: format!("{path}: {error}"),
            };
            if path == "/etc/centeral/vpn-helper.json"
                && error.kind() == io::ErrorKind::PermissionDenied
            {
                // An administrator-private parent is valid. Only the normally authorized helper
                // can inspect it; absence of unprivileged visibility is not a setup rejection.
                unverified.push(issue);
            } else {
                issues.push(issue);
            }
        }
    }
    for (name, program) in [
        ("IP route tools", "/usr/sbin/ip"),
        ("Firewall tools", "/usr/sbin/nft"),
    ] {
        if let Err(error) = trusted_network_program(Path::new(program)) {
            issues.push(SetupIssue {
                component: name,
                detail: error.to_string(),
            });
        }
    }
    match fs::metadata("/dev/net/tun") {
        Ok(metadata) if metadata.file_type().is_char_device() => {}
        Ok(_) => issues.push(SetupIssue {
            component: "TUN device",
            detail: "/dev/net/tun is not a character device".into(),
        }),
        Err(error) => issues.push(SetupIssue {
            component: "TUN device",
            detail: format!("/dev/net/tun: {error}"),
        }),
    }
    match fs::read_to_string("/proc/sys/net/ipv4/ip_forward") {
        Ok(value) if value.trim() == "1" => {}
        Ok(_) => issues.push(SetupIssue {
            component: "IPv4 forwarding",
            detail: "The administrator has not enabled IPv4 forwarding".into(),
        }),
        Err(error) => issues.push(SetupIssue {
            component: "IPv4 forwarding",
            detail: format!("Cannot observe the system forwarding setting: {error}"),
        }),
    }
    SetupObservation { issues, unverified }
}

/// Only fixed installation locations are considered. Never resolve an untrusted
/// symlink or search PATH; every chosen file and ancestor passes the same checks.
pub(crate) fn trusted_network_program(program: &Path) -> io::Result<&'static Path> {
    select_network_program(program, |path| trusted_file(path, true))
}

fn select_network_program(
    program: &Path,
    mut check: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<&'static Path> {
    let candidates = match program.to_str() {
        Some("/usr/bin/ip" | "/usr/sbin/ip") => ["/usr/bin/ip", "/usr/sbin/ip"],
        Some("/usr/bin/nft" | "/usr/sbin/nft") => ["/usr/bin/nft", "/usr/sbin/nft"],
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknown fixed network program",
            ));
        }
    };
    let mut errors = Vec::new();
    for candidate in candidates {
        let path = Path::new(candidate);
        match check(path) {
            Ok(()) => return Ok(path),
            Err(error) => errors.push(format!("{candidate}: {error}")),
        }
    }
    Err(io::Error::other(format!(
        "No trusted fixed network program: {}",
        errors.join("; ")
    )))
}

fn trusted_file(path: &Path, executable: bool) -> io::Result<()> {
    for current in path.ancestors() {
        let metadata = fs::symlink_metadata(current)?;
        if metadata.uid() != 0
            || metadata.permissions().mode() & 0o022 != 0
            || metadata.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Installation must be administrator-owned without writable or symbolic-link path components",
            ));
        }
        if current == path {
            if !metadata.is_file() || (executable && metadata.permissions().mode() & 0o111 == 0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Installed component has the wrong file type or executable mode",
                ));
            }
        } else if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid installation directory",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_network_tools_require_a_trusted_allowlisted_location() {
        for name in ["ip", "nft"] {
            let bin = format!("/usr/bin/{name}");
            let sbin = format!("/usr/sbin/{name}");
            let mut checked = Vec::new();
            let selected = select_network_program(Path::new(&sbin), |path| {
                checked.push(path.to_path_buf());
                if path == Path::new(&bin) {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "symlink ancestor",
                    ))
                }
            })
            .unwrap();
            assert_eq!(selected, Path::new(&bin));
            assert_eq!(checked, vec![Path::new(&bin).to_path_buf()]);

            for rejection in [
                io::ErrorKind::NotFound,
                io::ErrorKind::InvalidData,
                io::ErrorKind::PermissionDenied,
            ] {
                checked.clear();
                let selected = select_network_program(Path::new(&bin), |path| {
                    checked.push(path.to_path_buf());
                    if path == Path::new(&sbin) {
                        Ok(())
                    } else {
                        Err(io::Error::new(rejection, "first location rejected"))
                    }
                })
                .unwrap();
                assert_eq!(selected, Path::new(&sbin));
                assert_eq!(
                    checked,
                    vec![
                        Path::new(&bin).to_path_buf(),
                        Path::new(&sbin).to_path_buf()
                    ]
                );
            }
            let error = select_network_program(Path::new(&sbin), |_| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "untrusted metadata",
                ))
            })
            .unwrap_err();
            assert!(error.to_string().contains(&bin) && error.to_string().contains(&sbin));
        }
        for other in [
            "ip",
            "nft",
            "/tmp/ip",
            "/usr/local/bin/ip",
            "/usr/bin/../sbin/ip",
            "/bin/ip",
        ] {
            let error = select_network_program(Path::new(other), |_| {
                panic!("unknown path reached metadata validation")
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
