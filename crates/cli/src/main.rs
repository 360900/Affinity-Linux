use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use affinity_linux_core::config::{
    Config, GpuBackend, default_prefix, expand_home, validate_prefix,
};
use affinity_linux_core::deps;
use affinity_linux_core::distro::OsRelease;
use affinity_linux_core::doctor::{self, DoctorReport};
use affinity_linux_core::gpu;
use affinity_linux_core::http;
use affinity_linux_core::install::{self, SetupOptions};
use affinity_linux_core::launch;
use affinity_linux_core::manifest::now_epoch;
use affinity_linux_core::packages::{self, Elevation, PlanRunOptions};
use affinity_linux_core::runner::Stream;
use affinity_linux_core::uninstall;
use affinity_linux_core::wine;

mod display;

#[derive(Parser)]
#[command(
    name = "affinity-linux",
    version,
    about = "One-click Affinity v3 installer for Linux"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show distro, GPU, dependency and prefix status
    #[command(hide = true)]
    Doctor {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Check and install system packages needed by the installer
    #[command(hide = true)]
    Deps {
        /// Print the planned commands without changing the system
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Elevate with pkexec instead of sudo
        #[arg(long)]
        pkexec: bool,
    },
    /// Download and configure the patched Wine build
    #[command(hide = true)]
    WineSetup {
        /// Print the planned commands without downloading anything
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Wine build to install (11.21 or 11.20)
        #[arg(long)]
        version: Option<String>,
        /// Prefix override; does not change the saved config
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
    /// Install Affinity v3 into the configured prefix
    Install {
        /// Print the planned commands without changing the system
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Prefix override; saved to the config after a successful install
        #[arg(long)]
        prefix: Option<PathBuf>,
        /// Use a local Affinity setup executable instead of downloading it
        #[arg(long)]
        installer: Option<PathBuf>,
        /// Skip the system dependency installation step
        #[arg(long)]
        skip_deps: bool,
        /// Skip the Wine bootstrap step (use the existing prefix)
        #[arg(long)]
        skip_wine: bool,
        /// GPU backend override: vkd3d or dxvk
        #[arg(long, value_parser = ["vkd3d", "dxvk"])]
        gpu: Option<String>,
        /// Install the render GPU's OpenCL driver for Affinity's hardware
        /// acceleration: true or false (default: on for NVIDIA, off otherwise)
        #[arg(long, value_name = "BOOL", action = clap::ArgAction::Set)]
        opencl: Option<bool>,
        /// Wine DPI to set, 96 = 100% (default: detected from the display)
        #[arg(long, value_parser = clap::value_parser!(u32).range(96..=480))]
        dpi: Option<u32>,
    },
    /// Reinstall the latest Affinity build and re-apply post-install fixes
    Update {
        /// Print the planned commands without changing the system
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Prefix override; saved to the config after a successful update
        #[arg(long)]
        prefix: Option<PathBuf>,
        /// Use a local Affinity setup executable instead of downloading it
        #[arg(long)]
        installer: Option<PathBuf>,
    },
    /// Re-apply post-install fixes without reinstalling Affinity
    Repair {
        /// Print the planned commands without changing the system
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Prefix override
        #[arg(long)]
        prefix: Option<PathBuf>,
        /// Wine DPI to set, 96 = 100% (default: detected from the display)
        #[arg(long, value_parser = clap::value_parser!(u32).range(96..=480))]
        dpi: Option<u32>,
    },
    /// Launch Affinity with the correct Wine environment
    Launch {
        /// Print the environment without starting Affinity
        #[arg(long)]
        dry_run: bool,
        /// Prefix override; does not change the saved config
        #[arg(long)]
        prefix: Option<PathBuf>,
        /// Experimental: use Wine's Wayland driver instead of XWayland
        #[arg(long)]
        wayland: bool,
        /// Extra arguments forwarded to the Affinity executable
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Remove the prefix and desktop entries, and reset the stored prefix
    Uninstall {
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Print what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Prefix override
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load()?;

    match cli.command {
        Command::Doctor { json } => {
            let report = doctor::run(&cfg);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report);
            }
            Ok(())
        }
        Command::Deps {
            dry_run,
            yes,
            pkexec,
        } => run_deps(&cfg, dry_run, yes, pkexec),
        Command::WineSetup {
            dry_run,
            yes,
            version,
            prefix,
        } => run_wine_setup(&cfg, dry_run, yes, version, prefix),
        Command::Install {
            dry_run,
            yes,
            prefix,
            installer,
            skip_deps,
            skip_wine,
            gpu,
            opencl,
            dpi,
        } => run_install(
            &cfg, dry_run, yes, prefix, installer, skip_deps, skip_wine, gpu, opencl, dpi,
        ),
        Command::Update {
            dry_run,
            yes,
            prefix,
            installer,
        } => run_update(&cfg, dry_run, yes, prefix, installer),
        Command::Repair {
            dry_run,
            yes,
            prefix,
            dpi,
        } => run_repair(&cfg, dry_run, yes, prefix, dpi),
        Command::Launch {
            dry_run,
            prefix,
            wayland,
            args,
        } => run_launch(&cfg, dry_run, prefix, wayland, args),
        Command::Uninstall {
            yes,
            dry_run,
            prefix,
        } => run_uninstall(&cfg, yes, dry_run, prefix),
    }
}

fn print_report(report: &DoctorReport) {
    println!("affinity-linux doctor");
    println!(
        "  distro        {} (id={}, version={}, family={}, pkg={})",
        report.os.name(),
        report.os.id,
        report.os.version_id.as_deref().unwrap_or("-"),
        report.family.label(),
        report.package_manager.as_deref().unwrap_or("not found"),
    );

    if report.gpus.is_empty() {
        println!("  gpus          none detected");
    } else {
        for gpu in &report.gpus {
            println!("  gpu           {} [{}]", gpu.name, gpu.vendor.label());
        }
    }

    if report.vulkan_icds.is_empty() {
        println!("  vulkan        no ICD manifest found (install a Vulkan driver)");
    } else {
        println!("  vulkan        {}", report.vulkan_icds.join(", "));
    }

    println!(
        "  wine build    {}",
        report.wine_build.as_deref().unwrap_or("not installed")
    );
    println!(
        "  prefix        {} (exists={}, installed={})",
        report.prefix.display(),
        report.prefix_exists,
        report.installed
    );
    println!("  config        {}", report.config_path.display());

    let found = report.deps.iter().filter(|dep| dep.found).count();
    println!("  dependencies  {}/{} found", found, report.deps.len());
    for dep in &report.deps {
        let state = if dep.found {
            "ok"
        } else if dep.required {
            "MISSING"
        } else {
            "optional"
        };
        let version = dep.version.as_deref().unwrap_or("");
        println!("    {:<11} {:<9} {}", dep.command, state, version);
    }

    if let Some(manifest) = &report.manifest {
        println!(
            "  manifest      {} steps recorded, incomplete: {}",
            manifest.steps.len(),
            manifest.incomplete_steps().len()
        );
    }

    for note in &report.package_notes {
        println!("  note          {note}");
    }

    for error in &report.errors {
        println!("  error         {error}");
    }
}

fn resolve_prefix(prefix: Option<PathBuf>, cfg: &Config) -> PathBuf {
    expand_home(&prefix.unwrap_or_else(|| cfg.prefix.clone()))
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn run_wine_setup(
    cfg: &Config,
    dry_run: bool,
    yes: bool,
    version: Option<String>,
    prefix: Option<PathBuf>,
) -> Result<()> {
    if let Some(version) = &version
        && version != wine::WINE_VERSION
        && version != wine::WINE_FALLBACK_VERSION
    {
        bail!(
            "unsupported Wine version '{version}' (expected {} or {})",
            wine::WINE_VERSION,
            wine::WINE_FALLBACK_VERSION
        );
    }

    let os = OsRelease::detect_with_override(cfg.distro_override.as_deref())?;
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;

    println!(
        "wine setup for {} ({}, prefix {})",
        os.name(),
        os.family().label(),
        prefix.display()
    );
    println!(
        "  profile {}",
        version
            .as_deref()
            .map(|version| format!("Wine {version}"))
            .unwrap_or_else(|| format!(
                "Wine {} (fallback {})",
                wine::WINE_VERSION,
                wine::WINE_FALLBACK_VERSION
            ))
    );

    if !dry_run && !yes && !confirm("Download and configure the patched Wine build?")? {
        println!("aborted");
        return Ok(());
    }

    let log_path = if dry_run {
        None
    } else {
        let log_dir = prefix.join("logs");
        fs::create_dir_all(&log_dir)?;
        let path = log_dir.join(format!("wine-{}.log", now_epoch()));
        println!("  log     {}", path.display());
        Some(path)
    };

    let options = wine::SetupOptions {
        prefix,
        family: os.family(),
        dry_run,
        log_path,
        wine_version: version,
        dpi: None,
    };

    let report = wine::setup(&options, print_stream)?;

    if let Some(version) = &report.wine_version {
        println!("wine    {version}");
    }
    if let Some(backup) = &report.backup {
        println!("backup  {}", backup.display());
    }
    if !report.failed_components.is_empty() {
        println!(
            "warning: components failed: {}",
            report.failed_components.join(", ")
        );
    }

    Ok(())
}

/// An explicit `--dpi` wins; otherwise the display decides. Without a
/// detectable display the prefix's DPI is left alone.
fn resolve_dpi(dpi: Option<u32>) -> Option<u32> {
    if let Some(dpi) = dpi {
        println!("  dpi       {dpi} (--dpi)");
        return Some(dpi);
    }
    match display::detect_dpi() {
        Some((dpi, summary)) => {
            println!("  dpi       {summary}");
            Some(dpi)
        }
        None => {
            println!("  dpi       unchanged (no display detected)");
            None
        }
    }
}

fn print_stream(stream: Stream, line: &str) {
    match stream {
        Stream::Stdout => println!("{line}"),
        Stream::Stderr => eprintln!("{line}"),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "ok" } else { "skipped" }
}

#[allow(clippy::too_many_arguments)]
fn run_install(
    cfg: &Config,
    dry_run: bool,
    yes: bool,
    prefix: Option<PathBuf>,
    installer: Option<PathBuf>,
    skip_deps: bool,
    skip_wine: bool,
    gpu: Option<String>,
    opencl: Option<bool>,
    dpi: Option<u32>,
) -> Result<()> {
    let os = OsRelease::detect_with_override(cfg.distro_override.as_deref())?;
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;
    let installer = installer.map(|path| expand_home(&path));
    let backend = match gpu.as_deref() {
        Some("vkd3d") => GpuBackend::Vkd3d,
        Some("dxvk") => GpuBackend::Dxvk,
        Some(other) => bail!("unknown GPU backend '{other}'"),
        None => cfg.gpu_backend,
    };
    let render = gpu::render_vendor(&prefix);
    let opencl = opencl.unwrap_or_else(|| cfg.opencl_enabled(render));

    println!("install Affinity v3");
    println!("  distro    {} ({})", os.name(), os.family().label());
    println!("  prefix    {}", prefix.display());
    println!(
        "  installer {}",
        installer
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "download from affinity.studio".to_string())
    );
    println!(
        "  deps      {}",
        if skip_deps {
            "skipped"
        } else {
            "install if missing"
        }
    );
    if skip_wine {
        println!("  wine      reuse the existing prefix");
    } else {
        println!(
            "  wine      bootstrap {} (fallback {})",
            wine::WINE_VERSION,
            wine::WINE_FALLBACK_VERSION
        );
    }
    println!(
        "  backend   {}",
        match backend {
            GpuBackend::Vkd3d => "vkd3d",
            GpuBackend::Dxvk => "dxvk",
        }
    );
    println!("  opencl    {}", if opencl { "on" } else { "off" });
    let dpi = if skip_wine { None } else { resolve_dpi(dpi) };
    println!();

    let options = SetupOptions {
        prefix: prefix.clone(),
        installer,
        backend,
        opencl,
        dpi,
        dry_run,
        log_path: None,
        install_deps: !skip_deps,
        skip_wine,
        elevation: packages::default_elevation(),
        distro_override: cfg.distro_override.clone(),
    };

    if dry_run {
        install::install(&options, print_stream)?;
        return Ok(());
    }

    if !yes && !confirm(&format!("Install Affinity v3 into {}?", prefix.display()))? {
        println!("aborted");
        return Ok(());
    }

    fs::create_dir_all(&prefix)?;
    let log_dir = prefix.join("logs");
    fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("install-{}.log", now_epoch()));
    println!("  log       {}", log_path.display());

    let cancel_prefetch = Arc::new(AtomicBool::new(false));
    let prefetch = {
        let log_path = log_path.clone();
        let with_installer = options.installer.is_none();
        let cancel = cancel_prefetch.clone();
        std::thread::spawn(move || {
            install::prefetch_cancellable(
                Some(log_path),
                with_installer,
                Some(cancel),
                print_stream,
            )
        })
    };

    let mut options = options;
    options.log_path = Some(log_path);
    let outcome = install::install(&options, print_stream);
    cancel_prefetch.store(true, Ordering::Relaxed);
    let _ = prefetch.join();
    let outcome = outcome?;
    print_outcome(&outcome);

    let mut saved = cfg.clone();
    saved.prefix = prefix;
    saved.gpu_backend = backend;
    saved.set_opencl(opencl, render);
    saved.save()?;
    println!("saved install location and GPU settings in the config");
    Ok(())
}

fn print_outcome(outcome: &install::SetupReport) {
    if let Some(version) = &outcome.wine_version {
        println!("  wine          {version}");
    }
    if let Some(version) = &outcome.vkd3d_version {
        println!("  vkd3d         {version}");
    }
    if let Some(version) = &outcome.dxvk_version {
        println!("  dxvk          {version}");
    }
    if outcome.used_setup_ui {
        println!("note: the silent install failed; the Affinity setup window was used");
    }
    println!("  facades       {}", yes_no(outcome.facades));
    println!("  winmetadata   {}", yes_no(outcome.winmetadata));
    println!("  settings patch {}", yes_no(outcome.patched));
    println!("  native images {}", yes_no(outcome.native_images));
    println!("  plugin loader {}", yes_no(outcome.pluginloader));
    println!("  webview2      {}", yes_no(outcome.webview2));
    println!("  url handler   {}", yes_no(outcome.url_handler));

    if !outcome.failures.is_empty() {
        println!("completed with {} warning(s):", outcome.failures.len());
        for failure in &outcome.failures {
            println!("  - {failure}");
        }
    }
}

fn run_update(
    cfg: &Config,
    dry_run: bool,
    yes: bool,
    prefix: Option<PathBuf>,
    installer: Option<PathBuf>,
) -> Result<()> {
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;
    if !dry_run {
        install::ensure_installed(&prefix)?;
    }
    let installer = installer.map(|path| expand_home(&path));
    println!("update Affinity v3");
    println!("  prefix    {}", prefix.display());

    if !dry_run && !yes && !confirm(&format!("Update Affinity in {}?", prefix.display()))? {
        println!("aborted");
        return Ok(());
    }

    let log_path = if dry_run {
        None
    } else {
        let log_dir = prefix.join("logs");
        fs::create_dir_all(&log_dir)?;
        let path = log_dir.join(format!("update-{}.log", now_epoch()));
        println!("  log       {}", path.display());
        Some(path)
    };

    let options = SetupOptions {
        prefix: prefix.clone(),
        installer,
        backend: cfg.gpu_backend,
        opencl: false,
        dpi: None,
        dry_run,
        log_path,
        install_deps: false,
        skip_wine: true,
        elevation: packages::default_elevation(),
        distro_override: cfg.distro_override.clone(),
    };
    let outcome = install::update(&options, print_stream)?;
    print_outcome(&outcome);

    if !dry_run {
        let mut saved = cfg.clone();
        saved.prefix = prefix;
        saved.save()?;
    }
    Ok(())
}

fn run_repair(
    cfg: &Config,
    dry_run: bool,
    yes: bool,
    prefix: Option<PathBuf>,
    dpi: Option<u32>,
) -> Result<()> {
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;
    if !dry_run {
        install::ensure_installed(&prefix)?;
    }
    println!("repair Affinity v3");
    println!("  prefix    {}", prefix.display());
    let dpi = resolve_dpi(dpi);

    if !dry_run && !yes && !confirm(&format!("Repair Affinity in {}?", prefix.display()))? {
        println!("aborted");
        return Ok(());
    }

    let log_path = if dry_run {
        None
    } else {
        let log_dir = prefix.join("logs");
        fs::create_dir_all(&log_dir)?;
        let path = log_dir.join(format!("repair-{}.log", now_epoch()));
        println!("  log       {}", path.display());
        Some(path)
    };

    let render = gpu::render_vendor(&prefix);
    let options = SetupOptions {
        prefix,
        installer: None,
        backend: cfg.gpu_backend,
        opencl: cfg.opencl_enabled(render),
        dpi,
        dry_run,
        log_path,
        install_deps: false,
        skip_wine: true,
        elevation: packages::default_elevation(),
        distro_override: cfg.distro_override.clone(),
    };
    let outcome = install::repair(&options, print_stream)?;
    print_outcome(&outcome);
    Ok(())
}

fn run_launch(
    cfg: &Config,
    dry_run: bool,
    prefix: Option<PathBuf>,
    wayland: bool,
    args: Vec<String>,
) -> Result<()> {
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;
    if !dry_run {
        install::ensure_installed(&prefix)?;
    }
    let log_path = if dry_run {
        None
    } else {
        let log_dir = prefix.join("logs");
        fs::create_dir_all(&log_dir)?;
        let path = log_dir.join("launch.log");
        let _ = fs::write(&path, b"");
        Some(path)
    };
    let options = launch::LaunchOptions {
        prefix,
        args,
        dry_run,
        log_path,
        wayland,
    };
    let outcome = launch::launch(&options, print_stream)?;
    println!("target  {}", outcome.target.display());
    if let Some(backup) = outcome.quarantined {
        println!("quarantined  {}", backup.display());
    }
    Ok(())
}

fn run_uninstall(cfg: &Config, yes: bool, dry_run: bool, prefix: Option<PathBuf>) -> Result<()> {
    let prefix = resolve_prefix(prefix, cfg);
    validate_prefix(&prefix)?;
    if !dry_run
        && !yes
        && !confirm(&format!(
            "Remove {} and its desktop entries?",
            prefix.display()
        ))?
    {
        println!("aborted");
        return Ok(());
    }
    let log_path = if dry_run {
        None
    } else {
        let log_dir = http::cache_dir()?.join("logs");
        fs::create_dir_all(&log_dir)?;
        Some(log_dir.join(format!("uninstall-{}.log", now_epoch())))
    };
    let options = uninstall::UninstallOptions {
        prefix: prefix.clone(),
        dry_run,
        log_path,
    };
    let outcome = uninstall::uninstall(&options, print_stream)?;
    if dry_run {
        return Ok(());
    }
    if prefix == cfg.prefix {
        let mut saved = cfg.clone();
        saved.prefix = default_prefix();
        saved.save()?;
        println!("install location reset to {}", saved.prefix.display());
    }
    println!(
        "removed {} desktop entr{}, prefix removed={}",
        outcome.removed_entries,
        if outcome.removed_entries == 1 {
            "y"
        } else {
            "ies"
        },
        outcome.prefix_removed
    );
    Ok(())
}

fn run_deps(cfg: &Config, dry_run: bool, yes: bool, pkexec: bool) -> Result<()> {
    let os = OsRelease::detect_with_override(cfg.distro_override.as_deref())?;
    let plan = packages::plan(&os);

    println!(
        "dependency plan for {} ({})",
        os.name(),
        plan.family.label()
    );
    println!("  flavor  {}", plan.flavor);
    println!("  steps   {}", plan.steps.len());
    for note in &plan.notes {
        println!("  note    {note}");
    }

    if plan.steps.is_empty() {
        let checks = deps::check_all();
        let missing = deps::missing(&checks);
        let has_download = deps::has_download_tool(&checks);
        if missing.is_empty() && has_download {
            println!("all required dependencies are present");
            return Ok(());
        }
        bail!(
            "no automatic plan for this distribution; still missing: {}",
            install::format_missing_deps(&missing, has_download)
        );
    }

    if dry_run {
        let options = PlanRunOptions {
            dry_run: true,
            elevation: packages::default_elevation(),
            log_path: None,
        };
        packages::run_plan(&plan, &options, print_stream)?;
        return Ok(());
    }

    if !yes && !confirm("Proceed?")? {
        println!("aborted");
        return Ok(());
    }

    let elevation = if pkexec {
        Elevation::Pkexec
    } else if packages::is_root() {
        Elevation::None
    } else {
        Elevation::Sudo
    };
    match elevation {
        Elevation::Pkexec if deps::which("pkexec").is_none() => {
            bail!("pkexec was not found on PATH")
        }
        Elevation::Sudo if deps::which("sudo").is_none() => {
            bail!("sudo was not found; run as root or install sudo")
        }
        _ => {}
    }

    validate_prefix(&cfg.prefix)?;
    let log_dir = cfg.prefix.join("logs");
    fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("deps-{}.log", now_epoch()));
    println!("log     {}", log_path.display());

    let options = PlanRunOptions {
        dry_run: false,
        elevation,
        log_path: Some(log_path),
    };
    let outcome = packages::run_plan(&plan, &options, print_stream)?;
    println!("completed {} steps", outcome.completed.len());
    if !outcome.failed_optional.is_empty() {
        println!(
            "optional steps failed: {}",
            outcome.failed_optional.join(", ")
        );
    }

    let checks = deps::check_all();
    let missing = deps::missing(&checks);
    let has_download = deps::has_download_tool(&checks);
    if missing.is_empty() && has_download {
        println!("all required dependencies are present");
        Ok(())
    } else {
        bail!(
            "still missing: {}",
            install::format_missing_deps(&missing, has_download)
        )
    }
}
