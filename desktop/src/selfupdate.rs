//! the desktop app keeping itself up to date, from the github releases.
//!
//! it only offers an update when the latest release has a build of this app
//! for this platform (framecorder-x86_64.AppImage, framecorder-setup.exe,
//! framecorder-desktop-macos.dmg). on windows the update is the installer,
//! run silently: it replaces the installed app and starts it again. on linux
//! the new AppImage takes the old one's place. on a mac the new
//! framecorder.app comes out of the dmg and takes the old one's place.

use std::io::{Read, Write};
use std::path::PathBuf;

use serde::Deserialize;
use crate::prefs::Channel;
pub use signed::current_version;

#[allow(dead_code)]
#[path = "../../src/signed.rs"]
mod signed;

const RELEASES: &str = "https://api.github.com/repos/coah80/framecorder/releases";

pub fn is_nightly() -> bool {
    signed::nightly_id().is_some()
}

pub fn default_channel() -> Channel {
    if is_nightly() { Channel::Nightly } else { Channel::Release }
}

pub fn display_version(version: &str) -> String {
    match version.split_once("-nightly.") {
        Some((base, id)) => format!("{base} · nightly ({})", id.rsplit('.').next().unwrap_or(id)),
        None => version.to_string(),
    }
}

#[derive(Clone, Debug)]
pub struct Release {
    pub nightly: bool,
    pub version: String,
    /// where this platform's build is, and its size
    pub url: String,
    pub listing: String,
    pub signature: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn asset_name() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("framecorder-x86_64.AppImage")
    } else if cfg!(windows) {
        Some("framecorder-setup.exe")
    } else if cfg!(target_os = "macos") {
        Some("framecorder-desktop-macos.dmg")
    } else {
        None
    }
}

pub fn newer(latest: &str, current: &str) -> bool {
    !signed::at_least(current, latest)
}

fn offer(channel: Channel, version: &str, current: &str) -> bool {
    let nightly = signed::nightly_date(current).is_some();
    match channel {
        Channel::Release => nightly || newer(version, current),
        Channel::Nightly => !nightly || (version != current && signed::at_least(version, current)),
    }
}

/// the system's own root certificates, so this works behind a proxy that
/// inspects tls, like a lot of school and work networks have
fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    ureq::Agent::config_builder().tls_config(tls).build().into()
}

/// whether there's a newer desktop app than this one. blocking
pub fn check(channel: Channel) -> Result<Option<Release>, String> {
    // a linux build that isn't an AppImage is someone's own, it has nothing to swap
    if cfg!(target_os = "linux") && crate::appimage::file().is_none() {
        return Ok(None);
    }
    // the same on a mac outside a framecorder.app
    #[cfg(target_os = "macos")]
    if bundle().is_none() {
        return Ok(None);
    }
    let nightly = channel == Channel::Nightly;
    let path = if nightly { "tags/dev-build" } else { "latest" };
    let rel: GhRelease = agent()
        .get(format!("{RELEASES}/{path}"))
        .header("User-Agent", "framecorder-desktop")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_json()
        .map_err(|e| e.to_string())?;
    // a release without a build of this app for here has nothing to offer
    let url = |name: String| rel.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
    let Some(name) = asset_name() else { return Ok(None) };
    let (Some(listing), Some(signature)) = (url(format!("{name}.sha256")), url(format!("{name}.sig"))) else { return Ok(None) };
    let Some(asset) = rel.assets.iter().find(|a| a.name == name) else { return Ok(None) };
    let version = if nightly {
        ours(&text(&listing)?, &text(&signature)?, &signed::KEYS, name, true, None)?.version
    } else {
        rel.tag_name.trim_start_matches('v').to_string()
    };
    if !offer(channel, &version, &current_version()) {
        return Ok(None);
    }
    Ok(Some(Release {
        nightly,
        version,
        url: asset.browser_download_url.clone(),
        listing,
        signature,
        size: asset.size,
    }))
}

/// where an update downloads to: the temp folder for the windows installer
/// and the mac dmg, next to the AppImage on linux, so putting it in place is
/// a rename
fn update_path() -> Result<PathBuf, String> {
    if cfg!(windows) {
        return Ok(std::env::temp_dir().join("framecorder-setup.exe"));
    }
    if cfg!(target_os = "macos") {
        return Ok(std::env::temp_dir().join("framecorder-update.dmg"));
    }
    let file = crate::appimage::file().ok_or("this isn't running from an AppImage")?;
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".update");
    Ok(file.with_file_name(name))
}

fn ours(
    listing: &str, signature: &str, keys: &[[u8; 32]], name: &str, nightly: bool, version: Option<&str>,
) -> Result<signed::Listing, String> {
    let unsigned = "this update isn't signed by framecorder, so it wasn't installed";
    let listing = signed::verify(listing, signature, keys).ok_or(unsigned)?;
    if listing.name != name || signed::nightly_date(&listing.version).is_some() != nightly
        || version.is_some_and(|v| listing.version != v)
    {
        return Err(unsigned.into());
    }
    Ok(listing)
}

fn text(url: &str) -> Result<String, String> {
    let mut res = agent().get(url).header("User-Agent", "framecorder-desktop").call().map_err(|e| e.to_string())?;
    res.body_mut().with_config().limit(4096).read_to_string().map_err(|e| e.to_string())
}

/// downloads the new build, calling `progress` with 0 to 1. blocking
pub fn download(release: &Release, progress: impl Fn(f32)) -> Result<PathBuf, String> {
    let name = asset_name().ok_or("there's no framecorder for this system")?;
    let sum = ours(
        &text(&release.listing)?, &text(&release.signature)?, &signed::KEYS, name, release.nightly, Some(&release.version),
    )?.sum;
    let (url, size) = (release.url.as_str(), release.size);
    let dst = update_path()?;
    let mut res = agent().get(url).header("User-Agent", "framecorder-desktop").call().map_err(|e| e.to_string())?;
    let total = res.body().content_length().unwrap_or(size).max(1);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut reader = res.body_mut().as_reader();
    let mut out = std::fs::File::create(&dst).map_err(|e| format!("can't write {}: {e}", dst.display()))?;
    let (mut buf, mut done) = (vec![0u8; 64 * 1024], 0u64);
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        hash.update(&buf[..n]);
        done += n as u64;
        progress((done as f32 / total as f32).min(1.0));
    }
    out.sync_all().map_err(|e| e.to_string())?;
    let got: String = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
    if got != sum {
        drop(out);
        let _ = std::fs::remove_file(&dst);
        return Err("the update that downloaded isn't the one framecorder signed, so it wasn't installed".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
    }
    Ok(dst)
}

/// starts the installer, which waits for us to quit (it closes us if we
/// don't), installs over us and starts the new version
#[cfg(windows)]
pub fn apply_and_restart(setup: &PathBuf) -> Result<(), String> {
    std::process::Command::new(setup)
        .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("couldn't start the installer: {e}"))
}

/// puts the new AppImage where the old one is and starts it. the running one
/// keeps its own open copy until it quits
#[cfg(target_os = "linux")]
pub fn apply_and_restart(new: &PathBuf) -> Result<(), String> {
    use std::os::unix::process::CommandExt;

    let file = crate::appimage::file().ok_or("this isn't running from an AppImage")?;
    std::fs::rename(new, &file).map_err(|e| format!("couldn't put the update in place: {e}"))?;
    let mut cmd = std::process::Command::new(&file);
    cmd.arg("--after-update");
    // the AppImage runtime keeps the old version mounted until every copy of
    // a pipe it hands us is closed, and we'd pass ours on to the new version.
    // so the new one starts with nothing open but stdin, stdout and stderr.
    // close_range as a raw syscall, the glibc wrapper is too new for some distros
    unsafe {
        cmd.pre_exec(|| {
            #[cfg(target_os = "linux")]
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) == 0 {
                return Ok(());
            }
            for fd in 3..1024 {
                libc::close(fd);
            }
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// the framecorder.app we're running from, when we are
#[cfg(target_os = "macos")]
fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(PathBuf::from)
}

/// copies the new framecorder.app out of the dmg next to ours, swaps the two,
/// and leaves a shell to open it once we've quit. a second copy started
/// before then would find us still running and only bring our window up
#[cfg(target_os = "macos")]
pub fn apply_and_restart(dmg: &PathBuf) -> Result<(), String> {
    use std::process::Command;

    let app = bundle().ok_or("this isn't running from framecorder.app")?;
    let run = |cmd: &mut Command, what: &str| match cmd.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{what} failed ({s})")),
        Err(e) => Err(format!("{what} failed: {e}")),
    };
    let mount = std::env::temp_dir().join("framecorder-update");
    let staged = app.with_file_name(".framecorder-update.app");
    let old = app.with_file_name(".framecorder-old.app");
    let _ = std::fs::remove_dir_all(&staged);
    let _ = std::fs::remove_dir_all(&old);
    run(Command::new("hdiutil").arg("attach").arg("-quiet").arg("-nobrowse").arg("-readonly").arg("-mountpoint").arg(&mount).arg(dmg), "opening the update")?;
    let copied = run(Command::new("ditto").arg(mount.join("framecorder.app")).arg(&staged), "copying the update");
    let _ = Command::new("hdiutil").arg("detach").arg("-quiet").arg(&mount).status();
    copied?;
    std::fs::rename(&app, &old).map_err(|e| format!("couldn't put the update in place: {e}"))?;
    if let Err(e) = std::fs::rename(&staged, &app) {
        let _ = std::fs::rename(&old, &app);
        return Err(format!("couldn't put the update in place: {e}"));
    }
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_file(dmg);
    Command::new("sh")
        .arg("-c")
        .arg(r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; open "$2" --args --after-update"#)
        .arg("sh")
        .arg(std::process::id().to_string())
        .arg(&app)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{newer, offer, ours, Channel};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn an_update_is_only_the_file_we_signed_for_this_system_and_version() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let keys = [pair.public_key().as_ref().try_into().unwrap()];
        let listing = format!("{}  framecorder-setup.exe\nversion 0.2.1\n", "ab".repeat(32));
        let sign = |text: &str| pair.sign(&[b"framecorder release v1\n", text.as_bytes()].concat()).as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>();
        let signature = sign(&listing);
        let version = "0.2.1-nightly.20261218.ba6d571";
        let nightly = listing.replace("0.2.1", version);
        let sig = sign(&nightly);
        assert_eq!(ours(&nightly, &sig, &keys, "framecorder-setup.exe", true, None).unwrap().version, version);
        assert!(ours(&nightly, &sig, &keys, "framecorder-setup.exe", true, Some("0.2.1-nightly.20261219.1234567")).is_err());
        assert!(ours(&nightly, &sig, &keys, "framecorder-setup.exe", false, Some(version)).is_err());
        assert!(ours(&listing, &signature, &keys, "framecorder-setup.exe", true, None).is_err());
        let release = |listing: &str, signature: &str, keys: &[[u8; 32]], name: &str, version: &str| {
            ours(listing, signature, keys, name, false, Some(version)).map(|l| l.sum)
        };
        assert_eq!(release(&listing, &signature, &keys, "framecorder-setup.exe", "0.2.1"), Ok("ab".repeat(32)));
        assert!(release(&listing, "", &keys, "framecorder-setup.exe", "0.2.1").is_err());
        assert!(release(&listing, &signature, &super::signed::KEYS, "framecorder-setup.exe", "0.2.1").is_err());
        assert!(release(&listing, &signature, &keys, "framecorder-desktop-macos.dmg", "0.2.1").is_err());
        assert!(release(&listing, &signature, &keys, "framecorder-setup.exe", "0.3.0").is_err());
    }

    #[test]
    fn channel_switches_and_nightly_updates() {
        let current = "0.2.1-nightly.20261218.ba6d571";
        let next = "0.2.1-nightly.20261219.1234567";
        assert!(offer(Channel::Nightly, current, "0.3.0"));
        assert!(offer(Channel::Nightly, next, current));
        assert!(!offer(Channel::Nightly, current, current));
        assert!(!offer(Channel::Nightly, current, next));
        assert!(offer(Channel::Release, "0.2.0", current));
        assert!(!offer(Channel::Release, "0.2.0", "0.2.1"));
    }

    #[test]
    fn versions() {
        assert!(newer("v0.2.0", "0.1.1"));
        assert!(newer("0.1.10", "0.1.9"));
        assert!(!newer("v0.1.1", "0.1.1"));
        assert!(!newer("v0.1.0", "0.1.1"));
    }
}
