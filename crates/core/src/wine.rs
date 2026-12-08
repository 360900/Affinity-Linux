//! Patched Wine bootstrap for the Affinity prefix.
//!
//! Downloads a pinned ElementalWarrior build, links it into the prefix,
//! installs the winetricks runtimes, sets Windows 11 and verifies .NET
//! Framework 4.8. Moving a prefix to another pinned build updates it with
//! `wineboot -u`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::distro::Family;
use crate::http;
use crate::journal::Report;
use crate::manifest::now_epoch;
use crate::runner::{self, RunOptions, RunResult, Stream};
use crate::{WINE_DIR_NAME, app_exe, deps};

const DARK_THEME: &str = include_str!("../assets/wine-dark-theme.reg");
pub const WINE_VERSION: &str = "11.22";
pub const WINE_FALLBACK_VERSION: &str = "11.21";
/// jfacemyer/Affinity-on-Linux-Wine-Builder releases with the Affinity patch set,
/// pinned by content so a rebuilt release never installs untested.
const BUILDS: [(&str, &str, &str); 2] = [
    (
        WINE_VERSION,
        "11.22-r4",
        "9fb2dd34af92243be35b55ff787ef08ebd28ab8e151da2ff1428e55924077c03",
    ),
    (
        WINE_FALLBACK_VERSION,
        "11.21-r6",
        "4f74e8676b4f40d4e4fc24e610187c2a6bb16a135b9cf538edf1b4f5de9523e3",
    ),
];
const BUILD_PREFIX: &str = "ElementalWarrior-wine-";

/// Order matters: .NET first, then fonts and runtimes.
pub const WINETRICKS_COMPONENTS: &[&str] = &[
    "dotnet48",
    "corefonts",
    "vcrun2022",
    "msxml3",
    "msxml6",
    "tahoma",
    "renderer=vulkan",
];

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub prefix: PathBuf,
    pub family: Family,
    pub dry_run: bool,
    pub log_path: Option<PathBuf>,
    /// Force a specific build. Switching inside an initialized prefix is refused.
    pub wine_version: Option<String>,
    /// Wine DPI (LogPixels) to write; `None` leaves the prefix's DPI alone.
    pub dpi: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct SetupReport {
    pub wine_version: Option<String>,
    pub wine_dir: Option<PathBuf>,
    pub backup: Option<PathBuf>,
    pub failed_components: Vec<String>,
}

/// Download, link and configure the patched Wine build for `opts.prefix`.
pub fn setup<F>(opts: &SetupOptions, on_line: F) -> Result<SetupReport>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(opts.log_path.clone(), &mut sink);
    let prefix = &opts.prefix;

    crate::config::validate_prefix(prefix)?;
    if !opts.dry_run
        && prefix.exists()
        && !crate::config::looks_like_prefix(prefix)
        && fs::read_dir(prefix)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name();
                    name != std::ffi::OsStr::new("logs")
                        && name != std::ffi::OsStr::new(crate::manifest::MANIFEST_FILE)
                })
            })
            .unwrap_or(false)
    {
        bail!(
            "{} is not empty and does not look like a Wine prefix; choose another folder",
            prefix.display()
        );
    }
    report.info(format!("Wine setup for {}", prefix.display()));

    let mut backup = None;
    if needs_backup(prefix, opts.family) {
        let destination = backup_path(prefix);
        report.warn(format!(
            "incomplete Ubuntu-family prefix without Affinity; backing it up to {}",
            destination.display()
        ));
        if opts.dry_run {
            report.info(format!(
                "    mv {} {}",
                prefix.display(),
                destination.display()
            ));
        } else {
            kill_prefix(prefix, None, &mut report);
            if let Some(parent) = prefix.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            fs::rename(prefix, &destination).with_context(|| {
                format!(
                    "moving incomplete prefix {} to {}",
                    prefix.display(),
                    destination.display()
                )
            })?;
            fs::create_dir_all(prefix).with_context(|| format!("creating {}", prefix.display()))?;
            backup = Some(destination);
        }
    }

    if !opts.dry_run {
        fs::create_dir_all(prefix)
            .with_context(|| format!("creating prefix {}", prefix.display()))?;
    }

    let (wine_version, switched) = ensure_wine(
        prefix,
        opts.wine_version.as_deref(),
        opts.dry_run,
        &mut report,
    )?;
    let wine_dir = prefix.join(WINE_DIR_NAME);

    if prefix.join("system.reg").exists() {
        if switched && !opts.dry_run {
            update_prefix(prefix, &mut report)?;
        } else {
            report.info("prefix is already initialized");
        }
    } else if opts.dry_run {
        report.info(format!(
            "    WINEPREFIX={} {} -u",
            prefix.display(),
            wine_dir.join("bin/wineboot").display()
        ));
    } else {
        report.info("initializing the Wine prefix");
        kill_prefix(prefix, Some(&wine_dir), &mut report);
        let mut cmd = Command::new(wine_dir.join("bin/wineboot"));
        cmd.arg("-u");
        let mut run_opts = stream_opts(Some(Duration::from_secs(900)));
        run_opts.envs = wine_setup_env(prefix, &wine_dir);
        let result = run_logged(&mut report, cmd, run_opts)?;
        if !result.success() {
            bail!("wineboot failed\n{}", result.tail_text(20));
        }
        if !prefix.join("drive_c").is_dir() {
            bail!("prefix initialization did not create drive_c");
        }
    }

    if !opts.dry_run {
        disable_menu_builder(prefix, &mut report);
    }
    let failed_components = install_components(prefix, opts.dry_run, &mut report)?;
    configure_prefix(prefix, opts.dry_run, &mut report)?;
    if let Some(dpi) = opts.dpi {
        set_dpi(prefix, dpi, opts.dry_run, &mut report)?;
    }
    if !opts.dry_run {
        apply_opencl_guard(prefix, &mut report);
    }

    if !opts.dry_run {
        let registry_path = prefix.join("system.reg");
        let registry = fs::read_to_string(&registry_path).unwrap_or_default();
        if !has_dotnet48(&registry) {
            bail!(
                ".NET Framework 4.8 is not registered in {}; Affinity SetupUI.exe crashes without it. Remove the prefix and retry, optionally with Wine {WINE_FALLBACK_VERSION}.",
                registry_path.display()
            );
        }
        report.info(".NET Framework 4.8 is registered");
    }

    Ok(SetupReport {
        wine_version: Some(wine_version),
        wine_dir: Some(wine_dir),
        backup,
        failed_components,
    })
}

/// True when a prefix must be moved aside before reinstalling Wine.
pub fn needs_backup(prefix: &Path, family: Family) -> bool {
    family == Family::Ubuntu && prefix.join("system.reg").exists() && !app_exe(prefix).exists()
}

/// Sibling backup path that does not collide with an earlier backup.
pub fn backup_path(prefix: &Path) -> PathBuf {
    let parent = prefix.parent().unwrap_or_else(|| Path::new("."));
    let name = prefix
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "prefix".to_string());
    let base = format!("{name}.backup-{}", now_epoch());
    let mut candidate = parent.join(&base);
    let mut suffix = 1;
    while candidate.exists() {
        candidate = parent.join(format!("{base}-{suffix}"));
        suffix += 1;
    }
    candidate
}

/// .NET Framework 4.8 detection against the prefix's `system.reg` text.
pub fn has_dotnet48(system_reg: &str) -> bool {
    let mut in_block = false;
    let mut install = false;
    let mut release = false;
    let mut version = false;

    for line in system_reg.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_block && install && (release || version) {
                return true;
            }
            in_block = is_dotnet48_header(trimmed);
            install = false;
            release = false;
            version = false;
            continue;
        }
        if !in_block {
            continue;
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("\"install\"=dword:") {
            install = lower.ends_with("00000001");
        } else if let Some(value) = lower.strip_prefix("\"release\"=dword:") {
            if let Ok(value) = u32::from_str_radix(value.trim(), 16) {
                release = value >= 0x80e18;
            }
        } else if let Some(value) = lower.strip_prefix("\"version\"=\"") {
            version = value.starts_with("4.8");
        }
    }

    in_block && install && (release || version)
}

fn is_dotnet48_header(line: &str) -> bool {
    line.to_ascii_lowercase()
        .contains("net framework setup\\\\ndp\\\\v4\\\\full]")
}

fn install_components(prefix: &Path, dry_run: bool, report: &mut Report) -> Result<Vec<String>> {
    if !dry_run && deps::which("winetricks").is_none() {
        bail!("winetricks was not found on PATH; run `affinity-linux deps` first");
    }

    let wine_dir = prefix.join(WINE_DIR_NAME);
    let mut failed = Vec::new();
    let total = WINETRICKS_COMPONENTS.len();

    report.info("installing Winetricks runtimes (this can take 10-25 minutes)");
    for (index, component) in WINETRICKS_COMPONENTS.iter().enumerate() {
        report.info(format!("[{}/{}] winetricks {component}", index + 1, total));

        let cmd = winetricks_command(component);
        if dry_run {
            report.info(format!("    {}", describe(&cmd)));
            continue;
        }

        kill_prefix(prefix, Some(&wine_dir), report);
        let mut run_opts = stream_opts(Some(Duration::from_secs(1200)));
        run_opts.envs = wine_setup_env(prefix, &wine_dir);
        let result = run_logged(report, cmd, run_opts)?;

        if result.success() {
            report.info(format!("{component} installed"));
        } else {
            let reason = if result.stalled {
                "stalled and was stopped"
            } else {
                "failed"
            };
            report.warn(format!("{component} {reason}; continuing"));
            failed.push(component.to_string());
            kill_prefix(prefix, Some(&wine_dir), report);
        }
    }

    Ok(failed)
}

fn configure_prefix(prefix: &Path, dry_run: bool, report: &mut Report) -> Result<()> {
    let wine_dir = prefix.join(WINE_DIR_NAME);

    report.info("setting Windows version to 11");
    let winecfg = wine_dir.join("bin/winecfg");
    if dry_run {
        report.info(format!("    {} -v win11", winecfg.display()));
    } else if !winecfg.is_file() {
        report.warn(format!("{} is missing", winecfg.display()));
    } else {
        kill_prefix(prefix, Some(&wine_dir), report);
        let mut cmd = Command::new(&winecfg);
        cmd.args(["-v", "win11"]);
        let mut run_opts = stream_opts(Some(Duration::from_secs(300)));
        run_opts.envs = wine_setup_env(prefix, &wine_dir);
        let result = run_logged(report, cmd, run_opts)?;
        if !result.success() {
            report.warn("winecfg failed to set Windows 11; continuing");
        }
    }

    report.info("applying the Wine dark theme");
    let theme_path = prefix.join("wine-dark-theme.reg");
    let regedit = wine_dir.join("bin/regedit");
    if dry_run {
        report.info(format!(
            "    {} {}",
            regedit.display(),
            theme_path.display()
        ));
        return Ok(());
    }
    fs::write(&theme_path, DARK_THEME)?;
    let mut cmd = Command::new(&regedit);
    cmd.arg(&theme_path);
    let mut run_opts = stream_opts(Some(Duration::from_secs(120)));
    run_opts.envs = wine_setup_env(prefix, &wine_dir);
    let result = run_logged(report, cmd, run_opts);
    let _ = fs::remove_file(&theme_path);
    if !result?.success() {
        report.warn("dark theme import failed; continuing");
    }
    Ok(())
}

/// How the X server Wine draws on relates to the real display. Wine always
/// runs under X11 here, which on Wayland means XWayland.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XScaling {
    /// X11 clients get physical pixels: X11 sessions, KDE's default.
    Physical,
    /// GNOME's default: mutter renders X11 clients at 1x and upscales them.
    Upscaled,
    /// GNOME with `xwayland-native-scaling`: X11 clients get a canvas at the
    /// scale rounded up (2x at 125%), which mutter then shrinks.
    RoundedUp,
}

impl XScaling {
    pub fn label(&self) -> &'static str {
        match self {
            XScaling::Physical => "physical pixels",
            XScaling::Upscaled => "GNOME upscales X11 apps",
            XScaling::RoundedUp => "GNOME XWayland native scaling",
        }
    }
}

pub fn detect_x_scaling() -> XScaling {
    let gnome = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|desktop| desktop.to_ascii_lowercase().contains("gnome"))
        .unwrap_or(false);
    if !gnome || !crate::launch::wayland_session() {
        return XScaling::Physical;
    }
    let features = Command::new("gsettings")
        .args(["get", "org.gnome.mutter", "experimental-features"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    if has_native_xwayland_scaling(&features) {
        XScaling::RoundedUp
    } else {
        XScaling::Upscaled
    }
}

fn has_native_xwayland_scaling(features: &str) -> bool {
    features.contains("'xwayland-native-scaling'")
}

/// Wine DPI for a display, in the 12-DPI steps of Wine's scaling slider.
/// With physical pixels it is the larger of a resolution-based value and the
/// host scale. `resolution` is the monitor's physical size; without it only
/// the scale counts.
pub fn recommended_dpi(resolution: Option<(u32, u32)>, scale: f32, x: XScaling) -> u32 {
    match x {
        XScaling::Physical => {}
        XScaling::Upscaled => return 96,
        XScaling::RoundedUp => return (96 * scale.ceil().max(1.0) as u32).min(480),
    }
    let by_resolution = match resolution {
        Some((width, height)) if width >= 3840 || height >= 2160 => 192,
        Some((width, height)) if width >= 2560 || height >= 1440 => 144,
        _ => 96,
    };
    let steps = (96.0 * f64::from(scale) / 12.0).round() as u32;
    let by_scale = (steps * 12).clamp(96, 480);
    by_resolution.max(by_scale)
}

/// Write the Wine DPI into an existing prefix, e.g. during a repair.
pub fn apply_dpi<F>(
    prefix: &Path,
    dpi: u32,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<()>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    set_dpi(prefix, dpi, dry_run, &mut report)
}

fn set_dpi(prefix: &Path, dpi: u32, dry_run: bool, report: &mut Report) -> Result<()> {
    let wine_dir = prefix.join(WINE_DIR_NAME);
    report.info(format!(
        "setting Wine DPI to {dpi} ({}%)",
        (dpi * 100 + 48) / 96
    ));
    let mut cmd = Command::new(wine_dir.join("bin/wine"));
    cmd.args([
        "reg",
        "add",
        "HKEY_CURRENT_USER\\Control Panel\\Desktop",
        "/v",
        "LogPixels",
        "/t",
        "REG_DWORD",
        "/d",
        &dpi.to_string(),
        "/f",
    ]);
    if dry_run {
        report.info(format!("    {}", describe(&cmd)));
        return Ok(());
    }
    let mut run_opts = stream_opts(Some(Duration::from_secs(120)));
    run_opts.envs = wine_setup_env(prefix, &wine_dir);
    let result = run_logged(report, cmd, run_opts)?;
    if !result.success() {
        report.warn("could not set the Wine DPI; continuing");
    }
    Ok(())
}

fn winetricks_command(component: &str) -> Command {
    let mut cmd = Command::new("winetricks");
    cmd.args(["--unattended", "--no-isolate", "--optout"]);
    let verb = component.split('=').next().unwrap_or(component);
    if !verb.starts_with("dotnet") {
        cmd.arg("--force");
    }
    cmd.arg(component);
    cmd
}

/// Moves an existing prefix off a build that is no longer pinned. Returns the
/// new build, or `None` when the prefix already runs a pinned one.
pub fn upgrade<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<Option<String>>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    if installed_build(prefix).is_some_and(|tag| BUILDS.iter().any(|build| build.1 == tag)) {
        return Ok(None);
    }
    let (tag, switched) = ensure_wine(prefix, None, dry_run, &mut report)?;
    if switched && !dry_run {
        update_prefix(prefix, &mut report)?;
        apply_opencl_guard(prefix, &mut report);
    }
    Ok(Some(tag))
}

/// Returns the build in use and whether the prefix had another one before.
fn ensure_wine(
    prefix: &Path,
    requested: Option<&str>,
    dry_run: bool,
    report: &mut Report,
) -> Result<(String, bool)> {
    let installed = installed_build(prefix);
    let candidates = match requested {
        Some(version) => vec![release_for(version)?],
        None => {
            // Keep the installed version line, then fall back to the others.
            let line = installed.as_deref().and_then(|tag| tag.split("-r").next());
            let mut all: Vec<Release> = BUILDS.iter().map(Release::from).collect();
            all.sort_by_key(|release| Some(release.version) != line);
            all
        }
    };
    if let Some(tag) = &installed
        && candidates.first().is_some_and(|release| release.tag == tag)
    {
        report.info(format!("using existing Wine {tag}"));
        return Ok((tag.clone(), false));
    }
    if let Some(tag) = &installed {
        report.info(format!("replacing Wine {tag}"));
    }
    let tag = install_wine(prefix, &candidates, dry_run, report)?;
    if !dry_run {
        remove_other_builds(prefix, &tag);
    }
    Ok((tag, installed.is_some()))
}

/// Tag of the linked build: `11.21-r6`, or a bare version for older builds.
pub fn installed_build(prefix: &Path) -> Option<String> {
    let link = prefix.join(WINE_DIR_NAME);
    if !link.join("bin/wine").is_file() {
        return None;
    }
    let target = fs::read_link(&link).ok()?;
    let name = target.file_name()?.to_string_lossy();
    Some(name.strip_prefix(BUILD_PREFIX)?.to_string())
}

fn install_wine(
    prefix: &Path,
    candidates: &[Release],
    dry_run: bool,
    report: &mut Report,
) -> Result<String> {
    if dry_run {
        let release = &candidates[0];
        report.info(format!(
            "    curl -fL -o {} {}  # SHA-256 {}",
            http::cache_dir()?.join(release.cache_name()).display(),
            release.url(),
            release.sha256
        ));
        report.info(format!(
            "    tar -xJf <archive> -C {} && mv {}{}* {}",
            prefix.display(),
            BUILD_PREFIX,
            release.version,
            prefix.join(release.dir_name()).display()
        ));
        report.info(format!(
            "    ln -s {} {}",
            release.dir_name(),
            prefix.join(WINE_DIR_NAME).display()
        ));
        if let Some(fallback) = candidates.get(1) {
            report.info(format!(
                "    fallback: Wine {} if {} fails",
                fallback.tag, release.tag
            ));
        }
        return Ok(release.tag.to_string());
    }

    let mut errors = Vec::new();
    for release in candidates {
        let dir = prefix.join(release.dir_name());
        if dir.join("bin/wine").is_file() {
            report.info(format!("found extracted Wine {}", release.tag));
            link_wine(prefix, &dir)?;
            verify_wine(prefix, dry_run, report)?;
            return Ok(release.tag.to_string());
        }

        report.info(format!("downloading Wine {}", release.tag));
        let archive = match http::download_pinned(
            report,
            &release.url(),
            &release.cache_name(),
            release.sha256,
            Duration::from_secs(300),
        ) {
            Ok(archive) => archive,
            Err(error) => {
                report.warn(format!("Wine {} download failed: {error:#}", release.tag));
                errors.push(format!("{}: download failed", release.tag));
                continue;
            }
        };

        report.info(format!("extracting Wine {}", release.tag));
        let staging = prefix.join(format!(".wine-extract-{}", release.tag));
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging).with_context(|| format!("creating {}", staging.display()))?;
        let mut cmd = Command::new("tar");
        cmd.args(["-xJf"])
            .arg(&archive)
            .arg("-C")
            .arg(&staging)
            .args(["--no-same-owner", "--overwrite"]);
        let run_opts = stream_opts(Some(Duration::from_secs(1800)));
        let result = run_logged(report, cmd, run_opts)?;
        let staged = find_wine_dir(&staging, release.version);
        let (true, Some(staged)) = (result.success(), staged) else {
            let _ = fs::remove_dir_all(&staging);
            report.warn(format!(
                "Wine {} archive could not be extracted\n{}",
                release.tag,
                result.tail_text(10)
            ));
            errors.push(format!("{}: extraction failed", release.tag));
            continue;
        };

        let _ = fs::remove_dir_all(&dir);
        let moved = fs::rename(&staged, &dir)
            .with_context(|| format!("moving {} to {}", staged.display(), dir.display()));
        let _ = fs::remove_dir_all(&staging);
        moved?;

        link_wine(prefix, &dir)?;
        verify_wine(prefix, dry_run, report)?;
        return Ok(release.tag.to_string());
    }

    bail!(
        "could not install a working Wine build ({})",
        errors.join("; ")
    )
}

fn release_for(version: &str) -> Result<Release> {
    BUILDS
        .iter()
        .find(|build| build.0 == version)
        .map(Release::from)
        .with_context(|| {
            format!("unsupported Wine version '{version}' (expected {WINE_VERSION} or {WINE_FALLBACK_VERSION})")
        })
}

struct Release {
    version: &'static str,
    tag: &'static str,
    sha256: &'static str,
}

impl From<&(&'static str, &'static str, &'static str)> for Release {
    fn from(&(version, tag, sha256): &(&'static str, &'static str, &'static str)) -> Self {
        Release {
            version,
            tag,
            sha256,
        }
    }
}

impl Release {
    fn url(&self) -> String {
        format!(
            "https://github.com/jfacemyer/Affinity-on-Linux-Wine-Builder/releases/download/{}/{BUILD_PREFIX}{}.tar.xz",
            self.tag, self.version
        )
    }

    fn cache_name(&self) -> String {
        format!("{BUILD_PREFIX}{}.tar.xz", self.tag)
    }

    fn dir_name(&self) -> String {
        format!("{BUILD_PREFIX}{}", self.tag)
    }
}

fn find_wine_dir(dir: &Path, version: &str) -> Option<PathBuf> {
    let pattern = format!("{BUILD_PREFIX}{version}");
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&pattern))
                && path.join("bin/wine").is_file()
        })
}

/// Old builds are ~1 GB each and nothing links to them any more.
fn remove_other_builds(prefix: &Path, tag: &str) {
    let keep = format!("{BUILD_PREFIX}{tag}");
    for entry in fs::read_dir(prefix).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(BUILD_PREFIX) && name != keep && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// `wineboot -u`: brings a prefix up to date with the build it now uses.
fn update_prefix(prefix: &Path, report: &mut Report) -> Result<()> {
    let wine_dir = prefix.join(WINE_DIR_NAME);
    report.info("updating the prefix for the new Wine build");
    kill_prefix(prefix, Some(&wine_dir), report);
    let mut cmd = Command::new(wine_dir.join("bin/wineboot"));
    cmd.arg("-u");
    let mut run_opts = stream_opts(Some(Duration::from_secs(900)));
    run_opts.envs = wine_setup_env(prefix, &wine_dir);
    let result = run_logged(report, cmd, run_opts)?;
    kill_prefix(prefix, Some(&wine_dir), report);
    if !result.success() {
        bail!("wineboot -u failed\n{}", result.tail_text(20));
    }
    Ok(())
}

/// Affinity deadlocks at startup when OpenCL initialises on Wine 11.11 to
/// 11.18; the pinned builds fix it from 11.19. Older unpinned builds are
/// treated as affected. Elsewhere our override is removed again.
pub(crate) fn apply_opencl_guard(prefix: &Path, report: &mut Report) {
    let Some(tag) = installed_build(prefix) else {
        return;
    };
    let guard = opencl_hangs(&tag);
    if dll_disabled(prefix, "opencl") == guard {
        return;
    }
    report.info(if guard {
        format!("disabling OpenCL in the prefix: Affinity hangs at startup with it on Wine {tag}")
    } else {
        format!("re-enabling OpenCL in the prefix for Wine {tag}")
    });
    disable_dll(prefix, report, "opencl", guard);
}

/// winemenubuilder turns everything installed in the prefix into menu entries
/// and file types that bypass our launcher.
pub(crate) fn disable_menu_builder(prefix: &Path, report: &mut Report) {
    if !dll_disabled(prefix, "winemenubuilder.exe") {
        disable_dll(prefix, report, "winemenubuilder.exe", true);
    }
}

fn dll_disabled(prefix: &Path, dll: &str) -> bool {
    let user_reg = fs::read_to_string(prefix.join("user.reg")).unwrap_or_default();
    reg_value(&user_reg, "Software\\\\Wine\\\\DllOverrides", dll) == Some("\"\"")
}

/// Adds or removes an empty (disabled) DLL override.
fn disable_dll(prefix: &Path, report: &mut Report, dll: &str, disable: bool) {
    let key = "HKCU\\Software\\Wine\\DllOverrides";
    let wine_dir = prefix.join(WINE_DIR_NAME);
    let mut cmd = Command::new(wine_dir.join("bin/wine"));
    cmd.args([
        "reg",
        if disable { "add" } else { "delete" },
        key,
        "/v",
        dll,
    ]);
    if disable {
        cmd.args(["/d", ""]);
    }
    cmd.arg("/f");
    let mut run_opts = stream_opts(Some(Duration::from_secs(120)));
    run_opts.envs = wine_env(prefix, &wine_dir, "-all");
    let _ = run_logged(report, cmd, run_opts);
}

fn opencl_hangs(tag: &str) -> bool {
    let (version, pinned) = match tag.split_once("-r") {
        Some((version, _)) => (version, true),
        None => (tag, false),
    };
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    version >= (11, 11) && (version < (11, 19) || !pinned)
}

/// Raw value of `name` in a `.reg` file section (keys use `\\` separators).
fn reg_value<'a>(text: &'a str, section: &str, name: &str) -> Option<&'a str> {
    let header = format!("[{section}]");
    let quoted = format!("\"{name}\"=");
    text.lines()
        .skip_while(|line| !line.starts_with(&header))
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| line.strip_prefix(&quoted))
}

fn link_wine(prefix: &Path, extracted: &Path) -> Result<()> {
    let link = prefix.join(WINE_DIR_NAME);
    if let Ok(metadata) = link.symlink_metadata() {
        if metadata.file_type().is_symlink() || metadata.is_file() {
            fs::remove_file(&link)
                .with_context(|| format!("removing old Wine link {}", link.display()))?;
        } else if metadata.is_dir() {
            if link.join("bin/wine").is_file() {
                return Ok(());
            }
            bail!(
                "{} exists and is not a usable Wine build; remove it manually",
                link.display()
            );
        }
    }

    let target = extracted.strip_prefix(prefix).unwrap_or(extracted);
    std::os::unix::fs::symlink(target, &link)
        .with_context(|| format!("linking {} to {}", link.display(), target.display()))
}

fn verify_wine(prefix: &Path, dry_run: bool, report: &mut Report) -> Result<()> {
    let wine = prefix.join(WINE_DIR_NAME).join("bin/wine");
    if !wine.is_file() {
        bail!("Wine binary is missing at {}", wine.display());
    }
    if dry_run {
        report.info(format!("    {} --version", wine.display()));
        return Ok(());
    }

    let mut cmd = Command::new(&wine);
    cmd.arg("--version");
    let mut run_opts = stream_opts(Some(Duration::from_secs(120)));
    run_opts.envs = wine_setup_env(prefix, &prefix.join(WINE_DIR_NAME));
    let result = run_logged(report, cmd, run_opts)?;
    if !result.success() {
        bail!(
            "Wine binary at {} is not functional\n{}",
            wine.display(),
            result.tail_text(10)
        );
    }
    Ok(())
}

pub(crate) fn kill_prefix(prefix: &Path, wine_dir: Option<&Path>, report: &mut Report) {
    let wineserver = wine_dir
        .map(|dir| dir.join("bin/wineserver"))
        .filter(|path| path.is_file())
        .or_else(|| deps::which("wineserver"));
    let Some(wineserver) = wineserver else {
        return;
    };

    let mut cmd = Command::new(wineserver);
    cmd.arg("-k");
    let mut run_opts = stream_opts(Some(Duration::from_secs(30)));
    run_opts.echo = false;
    run_opts
        .envs
        .push(("WINEPREFIX".into(), prefix.display().to_string()));
    let _ = run_logged(report, cmd, run_opts);
}

pub(crate) fn wine_env(prefix: &Path, wine_dir: &Path, debug: &str) -> Vec<(String, String)> {
    let path = std::env::var("PATH").unwrap_or_default();
    vec![
        ("WINEPREFIX".into(), prefix.display().to_string()),
        ("WINEDEBUG".into(), debug.into()),
        ("WINESERVER_TIMEOUT".into(), "60".into()),
        ("WINETRICKS_GUI".into(), "none".into()),
        (
            "WINEDLLPATH".into(),
            wine_dir.join("lib/wine").display().to_string(),
        ),
        (
            "WINE".into(),
            wine_dir.join("bin/wine").display().to_string(),
        ),
        (
            "WINESERVER".into(),
            wine_dir.join("bin/wineserver").display().to_string(),
        ),
        (
            "PATH".into(),
            format!("{}:{path}", wine_dir.join("bin").display()),
        ),
    ]
}

fn wine_setup_env(prefix: &Path, wine_dir: &Path) -> Vec<(String, String)> {
    let mut envs = wine_env(prefix, wine_dir, "-all,fixme-all");
    envs.push(("WINEDLLOVERRIDES".into(), "mscoree=;mshtml=".into()));
    envs
}

/// No log file here: `run_logged` already writes every line through the report.
fn stream_opts(stall: Option<Duration>) -> RunOptions {
    let mut options = RunOptions::default();
    if let Some(stall) = stall {
        options = options.stall(stall);
    }
    options
}

fn run_logged(report: &mut Report, cmd: Command, opts: RunOptions) -> Result<RunResult> {
    runner::run(cmd, opts, |stream, line| report.line(stream, line))
}

fn describe(cmd: &Command) -> String {
    let mut parts = vec![cmd.get_program().to_string_lossy().to_string()];
    for arg in cmd.get_args() {
        parts.push(shell_quote(&arg.to_string_lossy()));
    }
    parts.join(" ")
}

fn shell_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_string();
    }
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=@+".contains(c))
    {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(prefix: &Path) -> SetupOptions {
        SetupOptions {
            prefix: prefix.to_path_buf(),
            family: Family::Arch,
            dry_run: true,
            log_path: None,
            wine_version: None,
            dpi: None,
        }
    }

    #[test]
    fn dpi_follows_resolution_and_scale() {
        let physical = XScaling::Physical;
        // 4K panel at 225%: the scale wins.
        assert_eq!(recommended_dpi(Some((3840, 2400)), 2.25, physical), 216);
        // 4K at 100%: the resolution wins.
        assert_eq!(recommended_dpi(Some((3840, 2160)), 1.0, physical), 192);
        assert_eq!(recommended_dpi(Some((2560, 1440)), 1.25, physical), 144);
        assert_eq!(recommended_dpi(Some((1920, 1080)), 1.0, physical), 96);
        assert_eq!(recommended_dpi(None, 1.5, physical), 144);
        assert_eq!(recommended_dpi(None, 0.5, physical), 96);
        assert_eq!(recommended_dpi(None, 8.0, physical), 480);
    }

    #[test]
    fn dpi_on_gnome_follows_how_mutter_scales_xwayland() {
        // mutter already upscales X11 apps; a higher DPI would double it.
        assert_eq!(
            recommended_dpi(Some((3840, 2400)), 2.0, XScaling::Upscaled),
            96
        );
        // Native scaling hands Wine a 2x canvas at 125%.
        assert_eq!(
            recommended_dpi(Some((2560, 1600)), 1.25, XScaling::RoundedUp),
            192
        );
        assert_eq!(recommended_dpi(None, 1.0, XScaling::RoundedUp), 96);
        assert_eq!(recommended_dpi(None, 2.5, XScaling::RoundedUp), 288);
    }

    #[test]
    fn reads_mutter_experimental_features() {
        assert!(has_native_xwayland_scaling(
            "['scale-monitor-framebuffer', 'xwayland-native-scaling']"
        ));
        assert!(!has_native_xwayland_scaling(
            "['scale-monitor-framebuffer']"
        ));
        assert!(!has_native_xwayland_scaling("@as []"));
    }

    #[test]
    fn dotnet48_registry_detection() {
        let good = r#"
[Software\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full] 1700000000
#time=1d9c0c0c0c0c0c0
"Install"=dword:00000001
"Release"=dword:00080e18
"Version"="4.8.03761"

[Software\\Microsoft\\Windows\\CurrentVersion]
"Version"="10.0"
"#;
        assert!(has_dotnet48(good));

        let wow = r#"
[Software\\Wow6432Node\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full] 1700000000
"Install"=dword:00000001
"Version"="4.8.03761"
"#;
        assert!(has_dotnet48(wow));

        let not_installed = r#"
[Software\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full] 1700000000
"Install"=dword:00000000
"Version"="4.8.03761"
"#;
        assert!(!has_dotnet48(not_installed));

        let too_old = r#"
[Software\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full] 1700000000
"Install"=dword:00000001
"Release"=dword:00000001
"Version"="4.7.03190"
"#;
        assert!(!has_dotnet48(too_old));

        let subkey_only = r#"
[Software\\Microsoft\\NET Framework Setup\\NDP\\v4\\Full\\Something] 1700000000
"Install"=dword:00000001
"Version"="4.8.03761"
"#;
        assert!(!has_dotnet48(subkey_only));
        assert!(!has_dotnet48(""));
    }

    #[test]
    fn winetricks_force_is_skipped_for_dotnet() {
        let dotnet: Vec<String> = winetricks_command("dotnet48")
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert!(!dotnet.iter().any(|arg| arg == "--force"));
        assert!(dotnet.contains(&"dotnet48".to_string()));

        let fonts: Vec<String> = winetricks_command("corefonts")
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert!(fonts.iter().any(|arg| arg == "--force"));

        let renderer: Vec<String> = winetricks_command("renderer=vulkan")
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert!(renderer.iter().any(|arg| arg == "--force"));
    }

    #[test]
    fn releases_are_pinned_builds() {
        let latest = release_for(WINE_VERSION).unwrap();
        assert_eq!(latest.tag, "11.22-r4");
        assert_eq!(latest.cache_name(), "ElementalWarrior-wine-11.22-r4.tar.xz");
        assert_eq!(latest.dir_name(), "ElementalWarrior-wine-11.22-r4");
        assert!(latest.url().ends_with(
            "jfacemyer/Affinity-on-Linux-Wine-Builder/releases/download/11.22-r4/ElementalWarrior-wine-11.22.tar.xz"
        ));
        assert!(BUILDS.iter().all(|build| build.2.len() == 64));
        assert!(release_for("11.19").is_err());
    }

    #[test]
    fn dry_run_does_not_touch_the_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("prefix");
        let mut lines = Vec::new();

        let report = setup(&options(&prefix), |_, line| lines.push(line.to_string())).unwrap();

        assert!(!prefix.exists());
        assert_eq!(report.wine_version.as_deref(), Some("11.22-r4"));
        let text = lines.join("\n");
        assert!(text.contains("ElementalWarrior-wine-11.22-r4.tar.xz"));
        assert!(text.contains("fallback: Wine 11.21-r6"));
        assert!(text.contains("wineboot"));
        assert!(text.contains("dotnet48"));
        assert!(text.contains("corefonts"));
        assert!(text.contains("renderer=vulkan"));
        assert!(text.contains("winecfg"));
        assert!(text.contains("regedit"));
    }

    fn fake_build(prefix: &Path, name: &str) {
        let build = prefix.join(name).join("bin");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("wine"), "fake").unwrap();
        let _ = fs::remove_file(prefix.join(WINE_DIR_NAME));
        std::os::unix::fs::symlink(name, prefix.join(WINE_DIR_NAME)).unwrap();
    }

    #[test]
    fn detects_build_from_symlink() {
        let dir = tempfile::tempdir().unwrap();
        fake_build(dir.path(), "ElementalWarrior-wine-11.19");
        assert_eq!(installed_build(dir.path()).as_deref(), Some("11.19"));
        fake_build(dir.path(), "ElementalWarrior-wine-11.22-r4");
        assert_eq!(installed_build(dir.path()).as_deref(), Some("11.22-r4"));
        assert!(find_wine_dir(dir.path(), "11.22").is_some());
        assert!(find_wine_dir(dir.path(), "11.21").is_none());
    }

    #[test]
    fn keeps_pinned_builds_and_replaces_others() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path();
        let mut sink = |_: Stream, _: &str| {};
        let mut report = Report::new(None, &mut sink);
        let mut chosen = |name: &str| {
            fake_build(prefix, name);
            ensure_wine(prefix, None, true, &mut report).unwrap()
        };
        assert_eq!(
            chosen("ElementalWarrior-wine-11.22-r4"),
            ("11.22-r4".into(), false)
        );
        assert_eq!(
            chosen("ElementalWarrior-wine-11.21-r6"),
            ("11.21-r6".into(), false)
        );
        assert_eq!(
            chosen("ElementalWarrior-wine-11.21-r4"),
            ("11.21-r6".into(), true)
        );
        assert_eq!(
            chosen("ElementalWarrior-wine-11.19"),
            ("11.22-r4".into(), true)
        );
    }

    #[test]
    fn opencl_is_off_where_affinity_hangs() {
        assert!(!opencl_hangs("11.21-r6"));
        assert!(!opencl_hangs("11.19-r10"));
        assert!(opencl_hangs("11.18-r1"));
        assert!(opencl_hangs("11.19"));
        assert!(!opencl_hangs("10.10"));
    }

    #[test]
    fn reads_reg_values_per_section() {
        let reg = "[Software\\\\Wine\\\\AppDefaults\\\\x.exe\\\\DllOverrides] 1\n\"opencl\"=\"builtin\"\n\n\
                   [Software\\\\Wine\\\\DllOverrides] 1733\n#time=1\n\"opencl\"=\"\"\n";
        let section = "Software\\\\Wine\\\\DllOverrides";
        assert_eq!(reg_value(reg, section, "opencl"), Some("\"\""));
        assert_eq!(reg_value(reg, section, "d3d12"), None);
        assert_eq!(reg_value("", section, "opencl"), None);
    }

    #[test]
    fn backup_only_applies_to_incomplete_ubuntu_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("prefix");
        fs::create_dir_all(&prefix).unwrap();
        fs::write(prefix.join("system.reg"), "WINE REGISTRY").unwrap();

        assert!(needs_backup(&prefix, Family::Ubuntu));
        assert!(!needs_backup(&prefix, Family::Arch));

        let exe = app_exe(&prefix);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "MZ").unwrap();
        assert!(!needs_backup(&prefix, Family::Ubuntu));
    }

    #[test]
    fn backup_paths_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join(".AffinityLinux");
        fs::create_dir_all(&prefix).unwrap();

        let first = backup_path(&prefix);
        fs::create_dir_all(&first).unwrap();
        let second = backup_path(&prefix);

        assert_ne!(first, second);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains(".backup-")
        );
    }
}
