use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use super::{decode_text, read_limited, MAX_BYTES};

pub const PDF_PAGES: usize = 12;
const PDF_SIDE: &str = "1200";
const PDF_MAX_INPUT: u64 = 64 * 1024 * 1024;
const PDF_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum PdfPage {
    Text(String),
    Png(Vec<u8>),
}

fn output_dir() -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.prefix("hisyocode-pdf-").tempdir()
}

pub fn pdf_pages(path: &Path) -> Vec<PdfPage> {
    let _span = crate::dlog::slow("file_preview.pdf");
    if std::fs::metadata(path).map_or(true, |meta| meta.len() > PDF_MAX_INPUT) {
        return Vec::new();
    }
    pages_using(path, OsStr::new("pdftotext"), OsStr::new("pdftoppm")).unwrap_or_else(|error| {
        crate::dlog::err("file_preview.pdf", &error.to_string());
        Vec::new()
    })
}

fn pages_using(path: &Path, text_tool: &OsStr, image_tool: &OsStr) -> io::Result<Vec<PdfPage>> {
    let dir = output_dir()?;
    let text_file = dir.path().join("text.txt");
    let last_page = PDF_PAGES.to_string();
    let mut text = crate::sys::cmd(text_tool);
    text.args(["-f", "1", "-l", &last_page, "-enc", "UTF-8", "-layout"])
        .arg(path)
        .arg(&text_file);
    let mut pages = run_tool(&mut text, Some(&text_file))
        .and_then(|()| {
            let data = read_limited(&text_file, MAX_BYTES)
                .and_then(decode_text)
                .map_err(io::Error::other)?;
            Ok(data
                .split_terminator('\x0c')
                .take(PDF_PAGES)
                .map(|page| page.trim().to_owned())
                .collect::<Vec<_>>())
        })
        .unwrap_or_else(|error| {
            crate::dlog::err("file_preview.pdf.text", &error.to_string());
            Vec::new()
        });
    if !pages.is_empty() && pages.iter().all(|page| !page.is_empty()) {
        return Ok(pages.into_iter().map(PdfPage::Text).collect());
    }

    let prefix = dir.path().join("page");
    let mut image = crate::sys::cmd(image_tool);
    image
        .args(["-f", "1", "-l", &last_page, "-scale-to", PDF_SIDE, "-png"])
        .arg(path)
        .arg(prefix);
    let mut images: [Option<Vec<u8>>; PDF_PAGES] = Default::default();
    if let Err(error) = run_tool(&mut image, None) {
        crate::dlog::err("file_preview.pdf.image", &error.to_string());
    } else {
        for entry in std::fs::read_dir(dir.path())? {
            let path = entry?.path();
            let Some(page) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| {
                    s.strip_prefix("page-")?
                        .strip_suffix(".png")?
                        .parse::<usize>()
                        .ok()
                })
                .filter(|page| (1..=PDF_PAGES).contains(page))
            else {
                continue;
            };
            images[page - 1] = read_limited(&path, 6 * MAX_BYTES).ok();
        }
    }
    let image_count = images
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |index| index + 1);
    if image_count == 0 && pages.iter().all(String::is_empty) {
        return Ok(Vec::new());
    }
    pages.resize(pages.len().max(image_count), String::new());
    Ok(pages
        .into_iter()
        .zip(images)
        .map(|(text, image)| match image {
            Some(png) if text.is_empty() => PdfPage::Png(png),
            _ => PdfPage::Text(text),
        })
        .collect())
}

fn run_tool(command: &mut Command, text_output: Option<&Path>) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + PDF_TIMEOUT;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!("PDF tool exited with {status}")))
                }
            }
            Ok(None) if Instant::now() >= deadline => {
                break Err(io::Error::from(io::ErrorKind::TimedOut))
            }
            Ok(None)
                if text_output.is_some_and(|path| {
                    std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES)
                }) =>
            {
                break Err(io::Error::other("PDF text exceeds the preview limit"))
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => break Err(error),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn pdf_output_directory_is_private() {
        let dir = output_dir().unwrap();
        let mode = dir.path().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn extracts_pdf_pages_and_cleans_up_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("text-tool");
        let input = dir.path().join("input.pdf");
        script(
            &tool,
            r#"for last; do previous="${current:-}"; current="$last"; done
printf '%s' "$current" > "$previous.output"
printf 'first\fsecond\f' > "$current""#,
        );
        std::fs::write(&input, "%PDF").unwrap();
        let pages = pages_using(
            &input,
            tool.as_os_str(),
            dir.path().join("missing").as_os_str(),
        )
        .unwrap();
        assert!(
            matches!(pages.as_slice(), [PdfPage::Text(first), PdfPage::Text(second)] if first == "first" && second == "second")
        );
        let used_path = std::fs::read_to_string(format!("{}.output", input.display())).unwrap();
        assert!(!Path::new(&used_path).exists());
        assert!(!Path::new(&used_path).parent().unwrap().exists());
    }

    #[test]
    fn missing_pdf_tools_leave_the_external_viewer_available() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(pages_using(
            &dir.path().join("input.pdf"),
            missing.as_os_str(),
            missing.as_os_str()
        )
        .unwrap()
        .is_empty());
    }
}
