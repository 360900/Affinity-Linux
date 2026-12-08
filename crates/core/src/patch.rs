//! Settings-save fix: NOPs the early-return block and base call at the start
//! of `Serif.Affinity.Application.OnMainWindowLoaded`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::cil::{self, Patched};
use crate::journal::Report;
use crate::runner::Stream;

const METHOD: &str = "OnMainWindowLoaded";

#[derive(Debug, Clone, Default)]
pub struct PatchOutcome {
    pub patched: bool,
    pub skipped: Option<String>,
}

pub fn apply<F>(
    prefix: &Path,
    dry_run: bool,
    log_path: Option<PathBuf>,
    on_line: F,
) -> Result<PatchOutcome>
where
    F: FnMut(Stream, &str),
{
    let mut sink = on_line;
    let mut report = Report::new(log_path, &mut sink);
    let dll = dll_path(prefix);
    report.info("Affinity settings patch");
    if dry_run {
        report.info(format!(
            "    NOP the start of Serif.Affinity.Application.{METHOD} in {}",
            dll.display()
        ));
        return Ok(PatchOutcome::default());
    }
    // Sources and builds staged by versions that compiled a patcher.
    let _ = fs::remove_dir_all(prefix.join("Patch"));

    let skip = |reason: String| PatchOutcome {
        patched: false,
        skipped: Some(reason),
    };
    let mut image = match fs::read(&dll) {
        Ok(image) => image,
        Err(_) => {
            let reason = format!("{} is missing", dll.display());
            report.warn(format!("skipping the settings patch: {reason}"));
            return Ok(skip(reason));
        }
    };
    let original = image.clone();
    match cil::nop_through_call(&mut image, "Serif.Affinity", "Application", METHOD, METHOD) {
        Ok(Patched::Already) => report.info("Serif.Affinity.dll is already patched"),
        Ok(Patched::Now) => {
            write(&dll.with_extension("dll.bak"), &original)?;
            write(&dll, &image)?;
            report.info("Serif.Affinity.dll patched for settings saving");
        }
        Err(error) => {
            report.warn(format!(
                "settings patch does not fit this Affinity build: {error:#}"
            ));
            return Ok(skip(format!("{error:#}")));
        }
    }
    Ok(PatchOutcome {
        patched: true,
        skipped: None,
    })
}

/// Replaces `path` atomically, so a crash never leaves a truncated DLL.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, bytes).with_context(|| format!("writing {}", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))
}

fn dll_path(prefix: &Path) -> PathBuf {
    prefix.join("drive_c/Program Files/Affinity/Affinity/Serif.Affinity.dll")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/patch-target.dll");

    fn apply_quiet(prefix: &Path, dry_run: bool) -> PatchOutcome {
        apply(prefix, dry_run, None, |_, _| {}).unwrap()
    }

    #[test]
    fn dry_run_has_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("Patch")).unwrap();
        assert!(!apply_quiet(dir.path(), true).patched);
        assert!(dir.path().join("Patch").exists());
    }

    #[test]
    fn patches_once_and_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dll_path(dir.path());
        fs::create_dir_all(dll.parent().unwrap()).unwrap();
        fs::create_dir_all(dir.path().join("Patch/AffinityPatcherSettings")).unwrap();
        fs::write(&dll, FIXTURE).unwrap();

        assert!(apply_quiet(dir.path(), false).patched);
        let patched = fs::read(&dll).unwrap();
        assert_ne!(patched, FIXTURE);
        assert_eq!(fs::read(dll.with_extension("dll.bak")).unwrap(), FIXTURE);
        assert!(!dir.path().join("Patch").exists());

        assert!(apply_quiet(dir.path(), false).patched);
        assert_eq!(fs::read(&dll).unwrap(), patched);
        assert_eq!(fs::read(dll.with_extension("dll.bak")).unwrap(), FIXTURE);
    }

    #[test]
    fn skips_a_missing_or_foreign_dll() {
        let dir = tempfile::tempdir().unwrap();
        assert!(apply_quiet(dir.path(), false).skipped.is_some());
        let dll = dll_path(dir.path());
        fs::create_dir_all(dll.parent().unwrap()).unwrap();
        fs::write(&dll, b"MZ not .NET").unwrap();
        assert!(apply_quiet(dir.path(), false).skipped.is_some());
        assert_eq!(fs::read(&dll).unwrap(), b"MZ not .NET");
    }
}
