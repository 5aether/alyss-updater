use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum SourceKey {
    Image,
    Flatpak,
    Brew,
    Container(usize),
}

#[derive(Clone)]
pub(crate) struct Container {
    pub(crate) name: String,
    pub(crate) image: String,
    pub(crate) status: String,
    /// Package manager found inside the container (empty if none found).
    pub(crate) pm: String,
}

#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) key: SourceKey,
    pub(crate) name: String,
    pub(crate) desc: String,
    pub(crate) available: bool,
    pub(crate) status: String,
    pub(crate) brew: Option<String>,
    pub(crate) container: Option<Container>,
}

fn is_executable(path: &PathBuf) -> bool {
    path.is_file()
        && path
            .metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

pub(crate) fn which(name: &str) -> Option<String> {
    if let Ok(paths) = std::env::var("PATH") {
        for dir in paths.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join(name);
            if is_executable(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn find_brew() -> Option<String> {
    let default = PathBuf::from("/home/linuxbrew/.linuxbrew/bin/brew");
    if is_executable(&default) {
        return Some(default.to_string_lossy().into_owned());
    }
    which("brew")
}

const CONTAINER_PMS: [&str; 9] = [
    "dnf5",
    "dnf",
    "yum",
    "apt-get",
    "pacman",
    "zypper",
    "apk",
    "xbps-install",
    "emerge",
];

fn container_pm_script() -> String {
    format!(
        "for p in {}; do command -v \"$p\" >/dev/null 2>&1 && {{ echo \"$p\"; exit 0; }}; done; exit 1",
        CONTAINER_PMS.join(" ")
    )
}

/// Find the package manager of a container. Fast path: exec directly in a
/// running container; fallback: start the container with distrobox enter.
fn detect_container_pm(name: &str) -> Option<String> {
    let script = container_pm_script();
    let manager = if which("podman").is_some() {
        Some("podman")
    } else if which("docker").is_some() {
        Some("docker")
    } else {
        None
    };
    if let Some(manager) = manager {
        if let Ok(out) = Command::new(manager)
            .args(["exec", name, "sh", "-lc", &script])
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(last) = text.lines().last() {
                    let pm = last.trim();
                    if CONTAINER_PMS.contains(&pm) {
                        return Some(pm.to_string());
                    }
                }
            }
        }
    }
    if let Ok(out) = Command::new("distrobox")
        .args(["enter", "--no-tty", name, "--", "sh", "-lc", &script])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(last) = text.lines().last() {
                let pm = last.trim();
                if CONTAINER_PMS.contains(&pm) {
                    return Some(pm.to_string());
                }
            }
        }
    }
    None
}

/// List all distrobox containers and detect their package manager.
pub(crate) fn distrobox_containers() -> Vec<Container> {
    if which("distrobox").is_none() {
        return Vec::new();
    }
    let mut rows: Vec<(String, String, String)> = Vec::new();
    if let Ok(out) = Command::new("distrobox")
        .args(["list", "--no-color"])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let parts: Vec<&str> = line.split('|').map(|p| p.trim()).collect();
                if parts.len() < 4 {
                    continue;
                }
                let id = parts[0];
                let name = parts[1];
                if id.is_empty() || name.is_empty() || id.eq_ignore_ascii_case("ID") {
                    continue;
                }
                rows.push((name.to_string(), parts[2].to_string(), parts[3].to_string()));
            }
        }
    }
    let mut containers = Vec::new();
    for (name, status, image) in rows {
        let pm = detect_container_pm(&name).unwrap_or_default();
        containers.push(Container {
            name,
            image,
            status,
            pm,
        });
    }
    containers
}

/// Shell command that updates packages with the given package manager.
pub(crate) fn container_update_command(pm: &str) -> String {
    match pm {
        "dnf5" => "sudo -n dnf5 upgrade -y".to_string(),
        "dnf" => "sudo -n dnf upgrade -y".to_string(),
        "yum" => "sudo -n yum update -y".to_string(),
        "apt-get" => "sudo -n apt-get update && sudo -n env DEBIAN_FRONTEND=noninteractive apt-get upgrade -y".to_string(),
        "pacman" => "sudo -n pacman -Syu --noconfirm".to_string(),
        "zypper" => "sudo -n zypper --non-interactive refresh && sudo -n zypper --non-interactive update".to_string(),
        "apk" => "sudo -n apk update && sudo -n apk upgrade".to_string(),
        "xbps-install" => "sudo -n xbps-install -Su".to_string(),
        "emerge" => "sudo -n emerge --sync && sudo -n emerge -uDN @world".to_string(),
        other => format!("sudo -n {other} upgrade -y"),
    }
}

pub(crate) fn build_sources(containers: &[Container]) -> Vec<Source> {
    let image_ok = which("bootc").is_some();
    let flatpak_ok = which("flatpak").is_some();
    let brew = find_brew();
    let mut sources = vec![
        Source {
            key: SourceKey::Image,
            name: "System image".to_string(),
            desc: "Alyss OS, kernel, drivers, Mandara and all RPM packages".to_string(),
            available: image_ok,
            status: if image_ok { "ready" } else { "not installed" }.to_string(),
            brew: None,
            container: None,
        },
        Source {
            key: SourceKey::Flatpak,
            name: "Flatpak apps".to_string(),
            desc: "Flathub apps and runtimes, system and user".to_string(),
            available: flatpak_ok,
            status: if flatpak_ok { "ready" } else { "not installed" }.to_string(),
            brew: None,
            container: None,
        },
        Source {
            key: SourceKey::Brew,
            name: "Homebrew apps".to_string(),
            desc: "Homebrew formulae and their dependencies".to_string(),
            available: brew.is_some(),
            status: if brew.is_some() {
                "ready"
            } else {
                "not set up yet"
            }
            .to_string(),
            brew,
            container: None,
        },
    ];
    for (index, container) in containers.iter().enumerate() {
        let known = !container.pm.is_empty();
        let desc = if known {
            format!("Distrobox container · {} · {}", container.pm, container.image)
        } else {
            format!("Distrobox container · {}", container.image)
        };
        sources.push(Source {
            key: SourceKey::Container(index),
            name: container.name.clone(),
            desc,
            available: known,
            status: if known {
                "ready"
            } else {
                "no package manager found"
            }
            .to_string(),
            brew: None,
            container: Some(container.clone()),
        });
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_commands() {
        assert!(container_update_command("dnf5").contains("dnf5 upgrade -y"));
        assert!(container_update_command("apt-get").contains("apt-get upgrade -y"));
        assert!(container_update_command("pacman").contains("pacman -Syu --noconfirm"));
        assert!(container_update_command("unknown-pm").contains("unknown-pm upgrade -y"));
    }
}
