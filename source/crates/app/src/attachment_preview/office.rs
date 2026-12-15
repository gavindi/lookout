//! Office documents previewed through LibreOffice (item 7.3.6).
//!
//! Word, Excel, PowerPoint, OpenDocument and RTF attachments are converted to
//! PDF by a headless `soffice` and shown on the dialog's PDF page. The
//! conversion is optional three times over: LibreOffice must be on `PATH`,
//! Lookout must not be sandboxed (a Flatpak or Snap can't start the host's
//! LibreOffice without a sandbox escape), and the "Preview Office documents"
//! setting must be on. Otherwise Office files keep Open and Save only.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gio, glib};
use lookout_core::BodyPart;
use sha2::{Digest, Sha256};

/// How long one conversion may take before LibreOffice is killed. The first
/// conversion also builds the LibreOffice profile, which takes a few seconds.
pub(crate) const CONVERSION_TIMEOUT: Duration = Duration::from_secs(60);

/// The program names looked for on `PATH`, in order.
const PROGRAMS: &[&str] = &["soffice", "libreoffice"];

/// How many converted documents are kept for the session.
const CACHE_ENTRIES: usize = 8;

/// The LibreOffice program this install may use for previews, found once.
pub(crate) fn office_program() -> Option<&'static Path> {
    static PROGRAM: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROGRAM.get_or_init(|| find_office_program(&|key| std::env::var_os(key), &|path| path.is_file())).as_deref()
}

/// The first of [`PROGRAMS`] on `PATH`, or `None` when sandboxed (a
/// `/.flatpak-info` file, or `SNAP` set) or when there is none. `env` and
/// `exists` stand in for the process environment and file system.
pub(crate) fn find_office_program(env: &dyn Fn(&str) -> Option<OsString>, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    if exists(Path::new("/.flatpak-info")) || env("SNAP").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let path = env("PATH")?;
    PROGRAMS.iter().find_map(|name| {
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|candidate| exists(candidate))
    })
}

/// The command line for converting `input` to a PDF in `outdir`, with
/// LibreOffice's user profile at `profile_uri`. The private profile is what
/// lets this run while the user has LibreOffice open: against a running
/// instance's profile, `soffice` hands the job over and exits at once without
/// converting anything.
pub(crate) fn soffice_argv(program: &Path, profile_uri: &str, outdir: &Path, input: &Path) -> Vec<OsString> {
    vec![
        program.into(),
        format!("-env:UserInstallation={profile_uri}").into(),
        "--headless".into(),
        "--norestore".into(),
        "--nologo".into(),
        "--nolockcheck".into(),
        "--convert-to".into(),
        "pdf".into(),
        "--outdir".into(),
        outdir.into(),
        input.into(),
    ]
}

/// Where conversions run: the program and its LibreOffice profile.
pub(crate) struct Converter {
    pub(crate) program: PathBuf,
    pub(crate) profile: PathBuf,
}

impl Converter {
    /// The install's LibreOffice with a profile kept under the user cache
    /// directory, so only the first conversion pays for building it.
    pub(crate) fn for_program(program: &Path) -> Converter {
        Converter {
            program: program.to_path_buf(),
            profile: glib::user_cache_dir().join("lookout").join("libreoffice-profile"),
        }
    }

    /// `bytes` (the attachment `part`) as PDF bytes. Answers from the
    /// session's cache when the same document was converted before; runs one
    /// conversion at a time, since a LibreOffice profile can't be shared by
    /// two running instances.
    pub(crate) async fn convert_to_pdf(&self, part: &BodyPart, bytes: &[u8]) -> Result<Rc<[u8]>, String> {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if let Some(pdf) = cached(&digest) {
            return Ok(pdf);
        }
        let _one_at_a_time = conversion_lock().lock().await;
        // Converted by an earlier request while this one waited.
        if let Some(pdf) = cached(&digest) {
            return Ok(pdf);
        }
        let workdir = std::env::temp_dir().join(format!("lookout-office-{}", uuid::Uuid::new_v4().simple()));
        let result = self.convert_in(&workdir, part, bytes).await;
        let _ = std::fs::remove_dir_all(&workdir);
        let pdf = result?;
        remember(digest, pdf.clone());
        Ok(pdf)
    }

    async fn convert_in(&self, workdir: &Path, part: &BodyPart, bytes: &[u8]) -> Result<Rc<[u8]>, String> {
        let failed = |e: std::io::Error| format!("Couldn't prepare the conversion: {e}");
        std::fs::create_dir_all(workdir).map_err(failed)?;
        std::fs::create_dir_all(&self.profile).map_err(failed)?;
        // The extension tells LibreOffice which import filter to use.
        let input = workdir.join(format!("document.{}", crate::window::attachment_extension(part)));
        std::fs::write(&input, bytes).map_err(failed)?;
        let profile_uri = gio::File::for_path(&self.profile).uri();
        let argv = soffice_argv(&self.program, &profile_uri, workdir, &input);
        let argv: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
        let process =
            gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_PIPE).map_err(|e| format!("Couldn't start LibreOffice: {e}"))?;
        let finished = process.communicate_future(None);
        let timeout = glib::timeout_future(CONVERSION_TIMEOUT);
        let stderr = match futures_util::future::select(finished, timeout).await {
            futures_util::future::Either::Left((Ok((_, stderr)), _)) => stderr,
            futures_util::future::Either::Left((Err(e), _)) => return Err(format!("LibreOffice failed: {e}")),
            futures_util::future::Either::Right(_) => {
                process.force_exit();
                return Err("LibreOffice took too long to convert the document".to_string());
            }
        };
        if !process.is_successful() {
            let detail = stderr
                .map(|b| String::from_utf8_lossy(&b).lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string())
                .unwrap_or_default();
            return Err(if detail.is_empty() {
                "LibreOffice couldn't convert the document".to_string()
            } else {
                format!("LibreOffice couldn't convert the document: {detail}")
            });
        }
        let pdf = std::fs::read(workdir.join("document.pdf")).map_err(|_| "LibreOffice couldn't convert the document".to_string())?;
        Ok(pdf.into())
    }
}

fn conversion_lock() -> &'static futures_util::lock::Mutex<()> {
    static LOCK: OnceLock<futures_util::lock::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| futures_util::lock::Mutex::new(()))
}

/// Converted PDFs by the SHA-256 of the original, newest last.
type ConvertedCache = RefCell<VecDeque<([u8; 32], Rc<[u8]>)>>;

thread_local! {
    static CONVERTED: ConvertedCache = const { RefCell::new(VecDeque::new()) };
}

fn cached(digest: &[u8; 32]) -> Option<Rc<[u8]>> {
    CONVERTED.with(|cache| cache.borrow().iter().find(|(d, _)| d == digest).map(|(_, pdf)| pdf.clone()))
}

fn remember(digest: [u8; 32], pdf: Rc<[u8]>) {
    CONVERTED.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.retain(|(d, _)| *d != digest);
        cache.push_back((digest, pdf));
        while cache.len() > CACHE_ENTRIES {
            cache.pop_front();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn finder(env: &[(&str, &str)], files: &[&str]) -> Option<PathBuf> {
        let env: HashMap<String, OsString> = env.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        let files: HashSet<PathBuf> = files.iter().map(PathBuf::from).collect();
        find_office_program(&|key| env.get(key).cloned(), &|path| files.contains(path))
    }

    #[test]
    fn office_program_is_found_on_path_in_order() {
        let path = [("PATH", "/opt/bin:/usr/bin")];
        assert_eq!(finder(&path, &["/usr/bin/soffice"]), Some(PathBuf::from("/usr/bin/soffice")));
        // `soffice` is preferred to `libreoffice`, whichever directory comes first.
        assert_eq!(finder(&path, &["/opt/bin/libreoffice", "/usr/bin/soffice"]), Some(PathBuf::from("/usr/bin/soffice")));
        assert_eq!(finder(&path, &["/opt/bin/libreoffice"]), Some(PathBuf::from("/opt/bin/libreoffice")));
        assert_eq!(finder(&path, &[]), None);
        assert_eq!(finder(&[], &["/usr/bin/soffice"]), None, "no PATH, nothing to search");
        // A relative PATH entry is never trusted.
        assert_eq!(finder(&[("PATH", "bin")], &["bin/soffice"]), None);
    }

    #[test]
    fn office_unavailable_when_sandboxed() {
        let path = ("PATH", "/usr/bin");
        assert_eq!(finder(&[path], &["/usr/bin/soffice", "/.flatpak-info"]), None, "Flatpak");
        assert_eq!(finder(&[path, ("SNAP", "/snap/lookout/12")], &["/usr/bin/soffice"]), None, "Snap");
        assert_eq!(finder(&[path, ("SNAP", "")], &["/usr/bin/soffice"]), Some(PathBuf::from("/usr/bin/soffice")));
    }

    #[test]
    fn soffice_argv_uses_private_profile() {
        let argv = soffice_argv(
            Path::new("/usr/bin/soffice"),
            "file:///home/u/.cache/lookout/libreoffice-profile",
            Path::new("/tmp/work"),
            Path::new("/tmp/work/document.docx"),
        );
        let argv: Vec<&str> = argv.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            argv,
            [
                "/usr/bin/soffice",
                "-env:UserInstallation=file:///home/u/.cache/lookout/libreoffice-profile",
                "--headless",
                "--norestore",
                "--nologo",
                "--nolockcheck",
                "--convert-to",
                "pdf",
                "--outdir",
                "/tmp/work",
                "/tmp/work/document.docx",
            ]
        );
    }

    #[test]
    fn converted_documents_are_cached_newest_last() {
        let pdf = |n: u8| -> Rc<[u8]> { vec![n].into() };
        for n in 0..(CACHE_ENTRIES as u8 + 2) {
            remember([n; 32], pdf(n));
        }
        // The oldest two fell out; the rest are there.
        assert!(cached(&[0; 32]).is_none());
        assert!(cached(&[1; 32]).is_none());
        assert_eq!(cached(&[2; 32]).as_deref(), Some(&[2u8][..]));
        // Remembering again moves an entry to the newest end.
        remember([2; 32], pdf(2));
        remember([100; 32], pdf(100));
        assert!(cached(&[2; 32]).is_some());
        assert!(cached(&[3; 32]).is_none());
    }

    /// The real thing, against the installed LibreOffice, with a throwaway
    /// profile. Slow (LibreOffice builds the profile), so run on request:
    /// `cargo test -p lookout-app --bin lookout -- --ignored office_converts`.
    #[test]
    #[ignore]
    fn office_converts_rtf_to_pdf() {
        let Some(program) = office_program() else {
            eprintln!("skipped: LibreOffice is not installed (or sandboxed)");
            return;
        };
        let profile = std::env::temp_dir().join(format!("lookout-test-lo-profile-{}", uuid::Uuid::new_v4().simple()));
        let converter = Converter {
            program: program.to_path_buf(),
            profile: profile.clone(),
        };
        let part = BodyPart {
            part_number: "2".into(),
            content_type: "application/rtf".into(),
            charset: None,
            transfer_encoding: None,
            filename: Some("letter.rtf".into()),
            cid: None,
            size: 0,
            is_attachment: true,
        };
        let rtf = br"{\rtf1\ansi Hello from an RTF attachment.\par}";
        let result = glib::MainContext::new().block_on(converter.convert_to_pdf(&part, rtf));
        let _ = std::fs::remove_dir_all(&profile);
        let pdf = result.expect("converts");
        assert!(pdf.starts_with(b"%PDF-"), "a PDF came back");
        // Converting the same bytes again is a cache hit, with no LibreOffice run.
        let missing = Converter {
            program: PathBuf::from("/nonexistent/soffice"),
            profile,
        };
        let again = glib::MainContext::new().block_on(missing.convert_to_pdf(&part, rtf)).expect("cached");
        assert_eq!(again, pdf);
    }
}
