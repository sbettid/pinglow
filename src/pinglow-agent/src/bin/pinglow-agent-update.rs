use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

const RELEASE_BASE: &str = "https://github.com/sbettid/pinglow/releases/download";
const SERVICE: &str = "pinglow-agent.service";

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn architecture() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        _ => bail!("unsupported architecture {}", std::env::consts::ARCH),
    }
}

async fn download(url: &str) -> Result<Vec<u8>> {
    reqwest::get(url)
        .await
        .with_context(|| format!("downloading {url}"))?
        .error_for_status()
        .with_context(|| format!("downloading {url}"))?
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .with_context(|| format!("reading {url}"))
}

fn checksum_for(checksums: &[u8], archive_name: &str) -> Result<String> {
    let text = std::str::from_utf8(checksums).context("release checksum file is not UTF-8")?;
    text.lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let checksum = fields.next()?;
            let name = fields.next()?.trim_start_matches('*');
            (name == archive_name).then_some(checksum.to_owned())
        })
        .filter(|checksum| {
            checksum.len() == 64 && checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .ok_or_else(|| anyhow::anyhow!("release checksum is missing"))
}

fn run(command: &mut Command) -> Result<()> {
    let status = command.status().context("starting command")?;
    if !status.success() {
        bail!("command exited with {status}");
    }
    Ok(())
}

fn validate_archive(archive: &Path) -> Result<()> {
    let output = Command::new("tar")
        .args(["-tzf", &archive.display().to_string()])
        .output()
        .context("listing update archive")?;
    if !output.status.success() {
        bail!("could not inspect update archive");
    }
    let entries = std::str::from_utf8(&output.stdout).context("archive listing is not UTF-8")?;
    for entry in entries.lines() {
        let entry = entry.trim_start_matches("./");
        if entry.starts_with('/')
            || entry.split('/').any(|component| component == "..")
            || entry.is_empty()
        {
            bail!("update archive contains unsafe path '{entry}'");
        }
    }
    Ok(())
}

fn install_file(source: &Path, destination: &Path, mode: u32) -> Result<()> {
    let staged = destination.with_extension("pinglow-new");
    let rollback = destination.with_extension("pinglow-old");
    let _ = fs::remove_file(&staged);
    let _ = fs::remove_file(&rollback);
    fs::copy(source, &staged).with_context(|| format!("staging {}", destination.display()))?;
    run(Command::new("chmod").args(["--", &format!("{mode:o}"), &staged.display().to_string()]))?;
    if destination.exists() {
        fs::rename(destination, &rollback)
            .with_context(|| format!("backing up {}", destination.display()))?;
    }
    if let Err(error) = fs::rename(&staged, destination) {
        if rollback.exists() {
            let _ = fs::rename(&rollback, destination);
        }
        return Err(error).with_context(|| format!("installing {}", destination.display()));
    }
    Ok(())
}

fn rollback(destinations: &[PathBuf]) -> Result<()> {
    for destination in destinations {
        let rollback = destination.with_extension("pinglow-old");
        if rollback.exists() {
            let _ = fs::remove_file(destination);
            fs::rename(rollback, destination)
                .with_context(|| format!("rolling back {}", destination.display()))?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if !nix::unistd::Uid::effective().is_root() {
        bail!("pinglow-agent-update must run as root");
    }
    let mut version = String::new();
    io::stdin().read_to_string(&mut version)?;
    let version = version.trim();
    if !valid_version(version) {
        bail!("invalid target agent version");
    }

    let architecture = architecture()?;
    let archive_name = format!("pinglow-agent-{version}-linux-{architecture}.tar.gz");
    let release_url = format!("{RELEASE_BASE}/{version}");
    let checksums = download(&format!("{release_url}/SHA256SUMS")).await?;
    let expected = checksum_for(&checksums, &archive_name)?;
    let archive = download(&format!("{release_url}/{archive_name}")).await?;
    let actual = format!("{:x}", Sha256::digest(&archive));
    if actual != expected {
        bail!("release checksum mismatch");
    }

    let temp_dir = PathBuf::from(format!(
        "/tmp/pinglow-agent-update-root-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir)?;
    let temp_dir = fs::canonicalize(temp_dir)?;
    let archive_path = temp_dir.join(&archive_name);
    fs::write(&archive_path, &archive)?;
    validate_archive(&archive_path)?;
    run(Command::new("tar").args([
        "-xzf",
        &archive_path.display().to_string(),
        "-C",
        &temp_dir.display().to_string(),
        "pinglow-agent",
        "pinglow-check-launcher",
        "pinglow-agent.service",
    ]))?;

    let agent = temp_dir.join("pinglow-agent");
    let launcher = temp_dir.join("pinglow-check-launcher");
    let unit = temp_dir.join("pinglow-agent.service");
    for asset in [&agent, &launcher, &unit] {
        if !asset.is_file() || fs::symlink_metadata(asset)?.file_type().is_symlink() {
            bail!("release archive is missing {}", asset.display());
        }
    }

    let destinations = vec![
        PathBuf::from("/usr/local/bin/pinglow-agent"),
        PathBuf::from("/usr/local/bin/pinglow-check-launcher"),
        PathBuf::from("/etc/systemd/system/pinglow-agent.service"),
    ];
    let install_result = (|| {
        install_file(&agent, &destinations[0], 0o755)?;
        install_file(&launcher, &destinations[1], 0o750)?;
        install_file(&unit, &destinations[2], 0o644)?;
        run(Command::new("systemctl").args(["daemon-reload"]))?;
        run(Command::new("systemctl").args(["restart", SERVICE]))?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(error) = install_result {
        let rollback_result = rollback(&destinations);
        run(Command::new("systemctl").args(["daemon-reload"])).ok();
        run(Command::new("systemctl").args(["restart", SERVICE])).ok();
        if let Err(rollback_error) = rollback_result {
            bail!("update failed ({error}); rollback failed ({rollback_error})");
        }
        return Err(error.context("update failed and was rolled back"));
    }
    for destination in &destinations {
        let _ = fs::remove_file(destination.with_extension("pinglow-old"));
    }
    let _ = fs::remove_dir_all(&temp_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_constrained() {
        assert!(valid_version("v0.21.0"));
        assert!(valid_version("0.21.0-beta_1"));
        assert!(!valid_version(""));
        assert!(!valid_version("../v0.21.0"));
        assert!(!valid_version("v0.21.0;rm"));
    }
}
