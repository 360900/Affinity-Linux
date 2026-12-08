//! Post-install extras: WinRT facades and metadata, PluginLoader, native
//! images, WebView2.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::deps::which;
use crate::http;
use crate::journal::Report;
use crate::manifest::now_epoch;
use crate::runner::{self, RunOptions, RunResult, Stream};
use crate::{WINE_DIR_NAME, app_exe, desktop, seven_zip_out, wine};

const DOTNET48_URL: &str = "https://download.visualstudio.microsoft.com/download/pr/7afca223-55d2-470a-8edc-6a1739ae3252/abd170b4b0ec15ad0222a809b761a036/ndp48-x86-x64-allos-enu.exe";
const DOTNET48_SHA256: &str = "95889d6de3f2070c07790ad6cf2000d33d9a1bdfc6a381725ab82ab1c314fd53";
const DOTNET48_INSTALLER: &str = "ndp48-x86-x64-allos-enu.exe";
const DOTNET48_CAB: &str = "x64-Windows10.0-KB4486153-x64.cab";
const FACADES: [(&str, &str); 2] = [
    (
        "System.Runtime.WindowsRuntime",
        "1e1e6b4ac4e758fe1066e315f7928c393e1216dbe55c318803dd107123e1a8e3",
    ),
    (
        "System.Runtime.WindowsRuntime.UI.Xaml",
        "8e035a8667213e5a87b69757251a00c7c5f72c5b1b8f7578ec20688629b189e1",
    ),
];

/// AffinityPluginLoader dev branch plus Wine fixes (Canva sign-in, quoted
/// launch arguments, runtime Direct2D patches), until upstream releases them.
const PLUGIN_RELEASE: &str =
    "https://github.com/jfacemyer/AffinityPluginLoader/releases/download/wine-fixes-4";
const PLUGIN_ASSETS: [(&str, &str); 2] = [
    (
        "affinitypluginloader-v0.3.0.zip",
        "5f254cda839a589ff8f17347c693bd4296e8e06079dc76a7d64f6a3b1ba1ca4a",
    ),
    (
        "winefix-v0.3.0.zip",
        "40297d01f5b15f39dea9872563293989058285a8ac9aa6eca2e0f2a65f960d02",
    ),
];
/// Microsoft's Evergreen standalone installer: always the latest runtime.
const WEBVIEW2_URL: &str = "https://go.microsoft.com/fwlink/?linkid=2124701";
const WEBVIEW2_FILE: &str = "MicrosoftEdgeWebView2RuntimeInstallerX64.exe";

pub fn install_facades<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<bool>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    report.info("WinRT facades for .NET 4.8");

    if facades_installed(prefix) && !dry_run {
        report.info("facades already present");
        return Ok(true);
    }
    if dry_run {
        let installer = dotnet48_cache_path()?;
        report.info(format!(
            "    curl -fL -o {} {DOTNET48_URL}",
            installer.display()
        ));
        report.info(format!(
            "    7z e -y -o<temp> {} {DOTNET48_CAB}",
            installer.display()
        ));
        report.info(
            "    7z e -y -o<temp>/dll <temp>/x64-Windows10.0-KB4486153-x64.cab msil_system.runtime.windowsruntime_b77a5c561934e089_*/*",
        );
        return Ok(true);
    }
    let registry = fs::read_to_string(prefix.join("system.reg")).unwrap_or_default();
    if !crate::wine::has_dotnet48(&registry) {
        report.warn("skipping facades: .NET Framework 4.8 is not registered");
        return Ok(false);
    }
    if which("7z").is_none() {
        report.warn("skipping facades: 7z is missing");
        return Ok(false);
    }

    let installer = dotnet48_cache_path()?;
    if !installer.exists() || http::sha256_file(&installer).unwrap_or_default() != DOTNET48_SHA256 {
        if installer.exists() {
            let _ = fs::remove_file(&installer);
        }
        http::download(
            &mut report,
            DOTNET48_URL,
            &installer,
            Duration::from_secs(300),
        )?;
        if http::sha256_file(&installer)? != DOTNET48_SHA256 {
            let _ = fs::remove_file(&installer);
            bail!("the .NET 4.8 installer failed its SHA-256 check");
        }
    }

    let temp = prefix.join(format!(".winrt-facades-{}", now_epoch()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    let mut cmd = Command::new("7z");
    cmd.args(["e", "-y"])
        .arg(seven_zip_out(&temp))
        .arg(&installer)
        .arg(DOTNET48_CAB);
    let _ = run(&mut report, cmd, &[], Duration::from_secs(600))?;
    let cab = temp.join(DOTNET48_CAB);
    if !cab.exists() {
        let _ = fs::remove_dir_all(&temp);
        report.warn("the .NET 4.8 Windows 10 servicing CAB was not found");
        return Ok(false);
    }

    let dll_dir = temp.join("dll");
    for (name, _) in FACADES {
        let pattern = format!("msil_{}_b77a5c561934e089_*/*", name.to_ascii_lowercase());
        let mut cmd = Command::new("7z");
        cmd.args(["e", "-y"])
            .arg(seven_zip_out(&dll_dir))
            .arg(&cab)
            .arg(pattern);
        let _ = run(&mut report, cmd, &[], Duration::from_secs(600))?;
    }

    for (name, expected) in FACADES {
        let source = dll_dir.join(format!("{}.dll", name.to_ascii_lowercase()));
        if !source.exists() {
            let _ = fs::remove_dir_all(&temp);
            report.warn(format!("{name}.dll was not found in the servicing CAB"));
            return Ok(false);
        }
        if http::sha256_file(&source)? != expected {
            let _ = fs::remove_dir_all(&temp);
            report.warn(format!("unexpected checksum for {name}.dll"));
            return Ok(false);
        }
        let target = gac_path(prefix, name);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::copy(&source, &target)?;
    }

    let _ = fs::remove_dir_all(&temp);
    report.info("WinRT facades installed into the GAC");
    Ok(true)
}

/// Microsoft's combined WinRT metadata (Windows SDK 10.0.26100.4948). Wine
/// resolves WinRT namespaces against it, which lets Affinity open a document
/// it is handed. The NuGet package is immutable, so a fixed byte range of it
/// is the file's deflate stream; the CRC-32 and size complete a gzip trailer.
const WINMD_PACKAGE: &str = "https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.cpp/10.0.26100.4948/microsoft.windows.sdk.cpp.10.0.26100.4948.nupkg";
const WINMD_DEFLATE: (u64, u64) = (82_893_899, 84_859_836);
const WINMD_TRAILER: [u8; 8] = [0x76, 0x2e, 0x6d, 0x9f, 0x00, 0x34, 0x70, 0x00];
const WINMD_SHA256: &str = "64f0038c4392ab8933a8a963d4898d6a481e0bb8d64f79b6948cd0d5d89c469c";
const WINMD: &str = "Windows.winmd";

pub fn install_winmetadata<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<bool>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    report.info("WinRT metadata (Windows.winmd)");
    let (first, last) = WINMD_DEFLATE;
    if dry_run {
        report.info(format!(
            "    curl -r {first}-{last} {WINMD_PACKAGE} | gzip -dc > system32/WinMetadata/{WINMD}"
        ));
        return Ok(true);
    }
    let system32 = prefix.join("drive_c/windows/system32");
    if !system32.is_dir() {
        report.warn("skipping WinRT metadata: the prefix has no system32");
        return Ok(false);
    }
    let dir = winmetadata_dir(prefix).unwrap_or_else(|| system32.join("WinMetadata"));
    let target = dir.join(WINMD);
    if http::sha256_file(&target).ok().as_deref() != Some(WINMD_SHA256) {
        let source = fetch_windows_winmd(&mut report)?;
        fs::create_dir_all(&dir)?;
        fs::copy(&source, &target).with_context(|| format!("copying {}", target.display()))?;
    }
    clear_shadowing_winmds(prefix, &mut report);
    report.info("Windows.winmd installed");
    Ok(true)
}

/// Wine's own per-namespace files shadow Windows.winmd: namespace lookup takes
/// the first file it finds walking up a namespace. wineboot copies them back
/// on every prefix update, so this runs after anything that can boot it.
pub(crate) fn clear_shadowing_winmds(prefix: &Path, report: &mut Report<'_>) {
    let Some(dir) = winmetadata_dir(prefix).filter(|dir| dir.join(WINMD).is_file()) else {
        return;
    };
    let aside = dir.join(".wine-shadowed");
    let moved = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("winmd"))
                && !path.ends_with(WINMD)
        })
        .filter(|path| {
            fs::create_dir_all(&aside).is_ok()
                && path
                    .file_name()
                    .is_some_and(|name| fs::rename(path, aside.join(name)).is_ok())
        })
        .count();
    if moved > 0 {
        report.info(format!(
            "moved {moved} shadowing Wine metadata file(s) to {}",
            aside.display()
        ));
    }
}

/// `system32/WinMetadata`, whatever case Wine created it in.
fn winmetadata_dir(prefix: &Path) -> Option<PathBuf> {
    fs::read_dir(prefix.join("drive_c/windows/system32"))
        .ok()?
        .flatten()
        .find(|entry| entry.file_name().eq_ignore_ascii_case("winmetadata"))
        .map(|entry| entry.path())
}

fn fetch_windows_winmd(report: &mut Report<'_>) -> Result<PathBuf> {
    let cached = http::cache_dir()?.join("Windows-10.0.26100.4948.winmd");
    if http::sha256_file(&cached).ok().as_deref() == Some(WINMD_SHA256) {
        return Ok(cached);
    }
    if which("gzip").is_none() {
        bail!("gzip is required to unpack Windows.winmd");
    }
    report.info(format!("downloading {WINMD} from {WINMD_PACKAGE}"));
    let (first, last) = WINMD_DEFLATE;
    let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    gz.extend(http::fetch_range(WINMD_PACKAGE, first, last)?);
    gz.extend(WINMD_TRAILER);
    fs::create_dir_all(http::cache_dir()?)?;
    let archive = cached.with_extension("winmd.gz");
    fs::write(&archive, gz)?;
    let output = Command::new("gzip").arg("-dc").arg(&archive).output();
    let _ = fs::remove_file(&archive);
    let output = output.context("running gzip")?;
    if !output.status.success() {
        bail!(
            "gzip could not unpack {WINMD}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    fs::write(&cached, output.stdout)?;
    if http::sha256_file(&cached)? != WINMD_SHA256 {
        let _ = fs::remove_file(&cached);
        bail!("{WINMD} does not match its pinned SHA-256");
    }
    Ok(cached)
}

pub fn install_plugin_loader<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<bool>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    let app_dir = prefix.join("drive_c/Program Files/Affinity/Affinity");
    report.info("AffinityPluginLoader + WineFix");
    if !app_dir.is_dir() && !dry_run {
        report.warn("skipping PluginLoader: Affinity is not installed");
        return Ok(false);
    }

    if dry_run {
        for (name, sha256) in PLUGIN_ASSETS {
            report.info(format!(
                "    curl -fLO {PLUGIN_RELEASE}/{name}  # SHA-256 {sha256}"
            ));
        }
        report.info("    extract both into the app directory, turn off redundant WineFix patches");
        return Ok(true);
    }

    let temp = prefix.join(format!(".pluginloader-{}", now_epoch()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    // Older WineFix shipped a d2d1.dll that now shadows the Wine d2d1 it patches.
    let _ = fs::remove_file(app_dir.join("d2d1.dll"));
    for (name, sha256) in PLUGIN_ASSETS {
        let tag = PLUGIN_RELEASE.rsplit('/').next().unwrap_or_default();
        let zip = http::download_pinned(
            &mut report,
            &format!("{PLUGIN_RELEASE}/{name}"),
            &format!("{tag}-{name}"),
            sha256,
            Duration::from_secs(300),
        )?;
        let out = temp.join(name);
        let mut cmd = Command::new("7z");
        cmd.args(["x", "-y"]).arg(seven_zip_out(&out)).arg(&zip);
        let result = run(&mut report, cmd, &[], Duration::from_secs(300))?;
        if !result.success() {
            let _ = fs::remove_dir_all(&temp);
            bail!("could not extract {name}");
        }
        copy_tree(&out, &app_dir)?;
    }
    configure_winefix(&app_dir, desktop::winrt_ready(prefix))?;

    let hook = app_dir.join("AffinityHook.exe");
    if !hook.exists() {
        let _ = fs::remove_dir_all(&temp);
        report.warn("AffinityHook.exe was not installed");
        return Ok(false);
    }

    // APL needs no first run: launching AffinityHook.exe is all it asks for,
    // and the launcher and desktop entry already do that.
    let _ = fs::remove_dir_all(&temp);
    report.info("PluginLoader + WineFix installed");
    Ok(true)
}

/// Windows precompiles installed .NET apps in the background; under Wine
/// nothing does, so Affinity JIT-compiles at every launch. Native images cut
/// the first studio switch from ~1.3 s to ~0.8 s. The 64-bit ngen can hang
/// under Wine 11's WoW64, so failing only warns.
pub fn precompile<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<bool>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    let framework = "C:\\windows\\Microsoft.NET\\Framework64\\v4.0.30319";
    let args = [
        format!("{framework}\\ngen.exe"),
        "install".into(),
        "C:\\Program Files\\Affinity\\Affinity\\Affinity.exe".into(),
    ];
    report.info("Compiling Affinity to native images (ngen)");
    if dry_run {
        report.info(format!("    wine {}", args.join(" ")));
        return Ok(true);
    }
    let ngen = prefix.join("drive_c/windows/Microsoft.NET/Framework64/v4.0.30319/ngen.exe");
    if !ngen.is_file() || !app_exe(prefix).is_file() {
        report.warn("skipping native images: ngen.exe or Affinity is missing");
        return Ok(false);
    }
    let wine_dir = prefix.join(WINE_DIR_NAME);
    let mut cmd = Command::new(wine_dir.join("bin/wine"));
    cmd.args(&args);
    let envs = wine::wine_env(prefix, &wine_dir, "-all");
    let result = run(&mut report, cmd, &envs, Duration::from_secs(900))?;
    if result.success() {
        report.info("Affinity compiled to native images");
        return Ok(true);
    }
    report.warn(format!(
        "ngen did not finish ({}); Affinity runs without native images",
        if result.stalled {
            "stalled".to_string()
        } else {
            result.status.to_string()
        }
    ));
    wine::kill_prefix(prefix, Some(&wine_dir), &mut report);
    Ok(false)
}

pub fn install_webview2<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<bool>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    report.info("Microsoft Edge WebView2 Runtime");

    let installed = webview2_installed(prefix);
    if dry_run {
        if installed {
            report.info("WebView2 is already installed");
        } else {
            report.info(format!(
                "    curl -fL -o <cache>/{WEBVIEW2_FILE} {WEBVIEW2_URL}"
            ));
            report.info(format!(
                "    WINEPREFIX={} {}/bin/wine <cache>/{WEBVIEW2_FILE}",
                prefix.display(),
                prefix.join(WINE_DIR_NAME).display()
            ));
        }
        report.info("    wine reg add HKLM\\System\\CurrentControlSet\\Services\\edgeupdate /v Start /d 4 /f");
        report.info("    wine reg add HKCU\\Software\\Wine\\AppDefaults\\msedgewebview2.exe /v Version /d win7 /f");
        return Ok(true);
    }

    if !installed {
        let wine_dir = prefix.join(WINE_DIR_NAME);
        let wine_bin = wine_dir.join("bin/wine");
        if !wine_bin.is_file() {
            report.warn("skipping WebView2: Wine is missing");
            return Ok(false);
        }
        let installer = fetch_webview2(&mut report, None)?;
        let envs = wine::wine_env(prefix, &wine_dir, "-all,fixme-all");
        let mut cmd = Command::new(&wine_bin);
        cmd.arg(&installer);
        let _ = run(&mut report, cmd, &envs, Duration::from_secs(1800));
    }

    apply_webview2_registry(prefix, &mut report)?;
    if webview2_installed(prefix) {
        report.info("WebView2 installed and configured");
        Ok(true)
    } else {
        report.warn("WebView2 was not found after the installer finished");
        Ok(false)
    }
}

fn apply_webview2_registry(prefix: &Path, report: &mut Report<'_>) -> Result<()> {
    let wine_dir = prefix.join(WINE_DIR_NAME);
    let wine_bin = wine_dir.join("bin/wine");
    let envs = wine::wine_env(prefix, &wine_dir, "-all,fixme-all");
    let entries = [
        (
            "HKLM\\System\\CurrentControlSet\\Services\\edgeupdate",
            "Start",
            "REG_DWORD",
            "4",
        ),
        (
            "HKLM\\System\\CurrentControlSet\\Services\\edgeupdatem",
            "Start",
            "REG_DWORD",
            "4",
        ),
        // The runtime installs as Windows 11, but run as Windows 11 its GPU
        // process dies and Affinity's Help stays empty.
        (
            "HKCU\\Software\\Wine\\AppDefaults\\msedgewebview2.exe",
            "Version",
            "REG_SZ",
            "win7",
        ),
    ];
    for (key, name, kind, value) in entries {
        let mut cmd = Command::new(&wine_bin);
        cmd.args(["reg", "add", key, "/v", name, "/t", kind, "/d", value, "/f"]);
        let _ = run(report, cmd, &envs, Duration::from_secs(60));
    }
    Ok(())
}

/// The runtime lives in a versioned folder, e.g.
/// `EdgeWebView/Application/142.0.3595.94/msedgewebview2.exe`.
fn webview2_installed(prefix: &Path) -> bool {
    ["Program Files (x86)", "Program Files"]
        .iter()
        .map(|programs| {
            prefix
                .join("drive_c")
                .join(programs)
                .join("Microsoft/EdgeWebView/Application")
        })
        .filter_map(|application| fs::read_dir(application).ok())
        .flatten()
        .flatten()
        .any(|entry| entry.path().join("msedgewebview2.exe").is_file())
}

fn facades_installed(prefix: &Path) -> bool {
    FACADES
        .iter()
        .all(|(name, _)| gac_path(prefix, name).exists())
}

fn gac_path(prefix: &Path, name: &str) -> PathBuf {
    prefix
        .join("drive_c/windows/Microsoft.NET/assembly/GAC_MSIL")
        .join(name)
        .join("v4.0_4.0.0.0__b77a5c561934e089")
        .join(format!("{name}.dll"))
}

fn dotnet48_cache_path() -> Result<PathBuf> {
    Ok(http::xdg_cache_home()?
        .join("winetricks/dotnet48")
        .join(DOTNET48_INSTALLER))
}

/// The WebView2 installer, from the shared download cache.
pub(crate) fn fetch_webview2(
    report: &mut Report<'_>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<PathBuf> {
    http::download_cached_cancellable(
        report,
        WEBVIEW2_URL,
        WEBVIEW2_FILE,
        Duration::from_secs(300),
        cancel,
    )
}

/// Turns off WineFix patches these installs don't need. The bezier split
/// guard hooks the fill triangulation in these Wine builds, so fills vanish
/// and heavy files hang; the builds limit splitting themselves. With WinRT
/// working, Affinity handles launch arguments itself, and the command-line
/// open fix would load each one again as a document, failing on add-ons.
/// WineFix keeps values it finds and fills in the rest.
fn configure_winefix(app_dir: &Path, winrt: bool) -> Result<()> {
    let config = app_dir.join("apl/config/winefix.toml");
    let text = fs::read_to_string(&config).unwrap_or_default();
    let settings = [
        ("bezier_split_guard", false),
        ("command_line_file_open", !winrt),
    ];
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| {
            let key = line.split('=').next().unwrap_or_default().trim();
            !settings.iter().any(|(name, _)| *name == key)
        })
        .map(str::to_string)
        .collect();
    let at = match lines.iter().position(|line| line.trim() == "[patches]") {
        Some(index) => index + 1,
        None => {
            lines.push("[patches]".into());
            lines.len()
        }
    };
    for (offset, (name, value)) in settings.iter().enumerate() {
        lines.insert(at + offset, format!("{name} = {value}"));
    }
    fs::create_dir_all(config.parent().context("winefix.toml has no parent")?)?;
    fs::write(&config, lines.join("\n") + "\n")
        .with_context(|| format!("writing {}", config.display()))
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn run(
    report: &mut Report<'_>,
    cmd: Command,
    envs: &[(String, String)],
    stall: Duration,
) -> Result<RunResult> {
    let mut options = RunOptions::default().stall(stall);
    for (key, value) in envs {
        options = options.env(key.clone(), value.clone());
    }
    runner::run(cmd, options, |stream, line| report.line(stream, line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facade_paths_match_the_gac_layout() {
        let path = gac_path(Path::new("/p"), "System.Runtime.WindowsRuntime");
        assert!(path.ends_with(
            "GAC_MSIL/System.Runtime.WindowsRuntime/v4.0_4.0.0.0__b77a5c561934e089/System.Runtime.WindowsRuntime.dll"
        ));
    }

    #[test]
    fn webview2_detection_looks_both_program_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!webview2_installed(dir.path()));
        let application = dir
            .path()
            .join("drive_c/Program Files (x86)/Microsoft/EdgeWebView/Application");
        fs::create_dir_all(application.join("SetupMetrics")).unwrap();
        assert!(!webview2_installed(dir.path()));
        let exe = application.join("142.0.3595.94/msedgewebview2.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(exe, b"exe").unwrap();
        assert!(webview2_installed(dir.path()));
    }

    #[test]
    fn shadowing_winmds_move_aside_only_beside_windows_winmd() {
        let dir = tempfile::tempdir().unwrap();
        let meta = dir.path().join("drive_c/windows/system32/winmetadata");
        fs::create_dir_all(&meta).unwrap();
        fs::write(meta.join("windows.foundation.winmd"), b"wine").unwrap();
        let mut sink = |_: Stream, _: &str| {};
        let mut report = Report::new(None, &mut sink);

        clear_shadowing_winmds(dir.path(), &mut report);
        assert!(meta.join("windows.foundation.winmd").exists());

        fs::write(meta.join(WINMD), b"combined").unwrap();
        clear_shadowing_winmds(dir.path(), &mut report);
        assert!(!meta.join("windows.foundation.winmd").exists());
        assert!(
            meta.join(".wine-shadowed/windows.foundation.winmd")
                .exists()
        );
        assert!(meta.join(WINMD).exists());
        assert_eq!(winmetadata_dir(dir.path()), Some(meta));
    }

    /// `XDG_CACHE_HOME=$(mktemp -d) cargo test -- --ignored fetches_windows_winmd`
    #[test]
    #[ignore = "downloads from api.nuget.org"]
    fn fetches_windows_winmd() {
        let mut sink = |_: Stream, _: &str| {};
        let mut report = Report::new(None, &mut sink);
        let path = fetch_windows_winmd(&mut report).unwrap();
        assert_eq!(http::sha256_file(&path).unwrap(), WINMD_SHA256);
    }

    #[test]
    fn redundant_winefix_patches_are_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("apl/config/winefix.toml");
        configure_winefix(dir.path(), true).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "[patches]\nbezier_split_guard = false\ncommand_line_file_open = false\n"
        );

        fs::write(
            &config,
            "[general]\nx = 1\r\n[patches]\r\nbezier_split_guard = true\r\ncommand_line_file_open = false\r\ny = true\r\n",
        )
        .unwrap();
        configure_winefix(dir.path(), false).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "[general]\nx = 1\n[patches]\nbezier_split_guard = false\ncommand_line_file_open = true\ny = true\n"
        );
    }

    #[test]
    fn dry_runs_have_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        install_webview2(dir.path(), true, None, |_, line| {
            lines.push(line.to_string());
        })
        .unwrap();
        let text = lines.join("\n");
        assert!(text.contains(WEBVIEW2_FILE));
        assert!(text.contains("linkid=2124701"));

        assert!(install_plugin_loader(dir.path(), true, None, |_, _| {}).unwrap());
    }
}
