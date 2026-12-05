use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::Error;
use crate::parse::Session;
use crate::pdfout::Document;

pub struct Report {
    pub pages: usize,
    pub warnings: Vec<String>,
}

pub fn convert_file(
    src: &Path,
    dst: &Path,
    stop: &AtomicBool,
    mut progress: impl FnMut(u32, u32),
) -> Result<Report, Error> {
    let file = File::open(src).map_err(|e| Error::msg(format!("无法打开 {}: {e}", src.display())))?;
    let (bytes, report) = convert_reader(file, stop, &mut progress)?;
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::msg(format!("无法创建目录: {e}")))?;
    }
    let tmp = dst.with_extension("pdf.partial");
    std::fs::write(&tmp, bytes).map_err(|e| Error::msg(format!("无法写入: {e}")))?;
    if dst.exists() {
        std::fs::remove_file(dst).map_err(|e| Error::msg(format!("无法覆盖 {}: {e}", dst.display())))?;
    }
    std::fs::rename(&tmp, dst).map_err(|e| Error::msg(format!("无法保存 PDF: {e}")))?;
    Ok(report)
}

pub fn convert_reader<R: Read + Seek>(
    reader: R,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<(Vec<u8>, Report), Error> {
    let mut session = Session::open(reader)?;
    let parts = session.page_parts()?;
    let total = parts.len() as u32;
    if total == 0 {
        return Err(Error::msg("XPS 里没有页面"));
    }
    let mut doc = Document::new();
    for (index, part) in parts.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(Error::Stopped);
        }
        progress(index as u32 + 1, total);
        let page = session.parse_page(part)?;
        let mut extra = Vec::new();
        doc.add_page(session.package_mut(), &page, &mut extra)?;
        for warning in extra {
            session.push_warning(warning);
        }
    }
    let warnings = session.warnings().to_vec();
    let pages = parts.len();
    Ok((doc.finish(), Report { pages, warnings }))
}

pub struct Handle {
    stop: Arc<AtomicBool>,
}

impl Handle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct Job {
    pub id: u64,
    pub path: PathBuf,
    pub dest: PathBuf,
}

pub enum Event {
    Progress { id: u64, page: u32, total: u32 },
    Done { id: u64, path: PathBuf, detail: String },
    Failed { id: u64, err: String },
    Finished { stopped: bool },
}

pub fn start(jobs: Vec<Job>) -> (Handle, async_channel::Receiver<Event>) {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (tx, rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        let mut stopped = false;
        for job in jobs {
            if flag.load(Ordering::Relaxed) {
                stopped = true;
                break;
            }
            let id = job.id;
            let result = convert_file(&job.path, &job.dest, &flag, |page, total| {
                let _ = tx.send_blocking(Event::Progress { id, page, total });
            });
            match result {
                Ok(report) => {
                    let warn = if report.warnings.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", report.warnings.join("; "))
                    };
                    let _ = tx.send_blocking(Event::Done {
                        id,
                        path: job.dest,
                        detail: format!("{} 页{warn}", report.pages),
                    });
                }
                Err(Error::Stopped) => {
                    stopped = true;
                    let _ = tx.send_blocking(Event::Failed { id, err: "已停止".into() });
                    break;
                }
                Err(e) => {
                    let _ = tx.send_blocking(Event::Failed { id, err: e.to_string() });
                }
            }
        }
        let _ = tx.send_blocking(Event::Finished { stopped });
    });
    (Handle { stop }, rx)
}

pub fn is_xps_path(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            ext.eq_ignore_ascii_case("xps")
                || ext.eq_ignore_ascii_case("oxps")
                || ext.eq_ignore_ascii_case("pdf")
        }
        None => false,
    }
}

pub struct Sourced {
    /// 计算相对路径时去掉的根目录.
    pub anchor: PathBuf,
    /// 一次传入多个目录时, 用目录名把各自的树分开.
    pub label: Option<PathBuf>,
    pub path: PathBuf,
}

pub fn collect_inputs(paths: &[PathBuf]) -> Vec<PathBuf> {
    collect_sourced(paths).into_iter().map(|s| s.path).collect()
}

pub fn collect_sourced(paths: &[PathBuf]) -> Vec<Sourced> {
    collect_excluding(paths, None)
}

pub fn collect_excluding(paths: &[PathBuf], exclude: Option<&Path>) -> Vec<Sourced> {
    let multi = paths.len() > 1;
    let mut out = Vec::new();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if exclude.is_some_and(|root| contained_in(path, root)) {
            continue;
        }
        if meta.is_dir() {
            let label = if multi {
                path.file_name().map(PathBuf::from)
            } else {
                None
            };
            walk(path, path, label.as_deref(), exclude, 0, &mut out);
        } else if meta.is_file() {
            let anchor = path.parent().unwrap_or(Path::new("")).to_path_buf();
            walk(path, &anchor, None, exclude, 0, &mut out);
        }
    }
    out
}

const MAX_DEPTH: u32 = 64;

fn contained_in(path: &Path, root: &Path) -> bool {
    let path_c: Vec<_> = path.components().collect();
    let root_c: Vec<_> = root.components().collect();
    path_c.len() >= root_c.len()
        && path_c
            .iter()
            .zip(&root_c)
            .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
}

fn walk(path: &Path, anchor: &Path, label: Option<&Path>, exclude: Option<&Path>, depth: u32, out: &mut Vec<Sourced>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let Ok(rd) = std::fs::read_dir(path) else {
            return;
        };
        let mut kids: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        kids.sort();
        for kid in kids {
            if exclude.is_some_and(|root| contained_in(&kid, root)) {
                continue;
            }
            walk(&kid, anchor, label, exclude, depth + 1, out);
        }
        return;
    }
    if meta.is_file() && is_xps_path(path) {
        out.push(Sourced {
            anchor: anchor.to_path_buf(),
            label: label.map(PathBuf::from),
            path: path.to_path_buf(),
        });
    }
}

/// 把 `src` 相对 `anchor` 的目录结构接到 `out_dir` 下面, 扩展名改为 pdf.
pub fn mirror_pdf(out_dir: &Path, src: &Sourced, used: &mut Vec<String>) -> PathBuf {
    let mut rel = relative_to(&src.path, &src.anchor);
    if let Some(label) = &src.label {
        rel = label.join(rel);
    }
    rel.set_extension("pdf");
    claim_pdf(out_dir.join(rel), &src.path, used)
}

fn relative_to(path: &Path, root: &Path) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(root) {
        if !rel.as_os_str().is_empty() {
            return rel.to_path_buf();
        }
    }
    let path_c: Vec<_> = path.components().collect();
    let root_c: Vec<_> = root.components().collect();
    if path_c.len() > root_c.len()
        && path_c
            .iter()
            .zip(&root_c)
            .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
    {
        let mut rel = PathBuf::new();
        for c in &path_c[root_c.len()..] {
            rel.push(c.as_os_str());
        }
        return rel;
    }
    PathBuf::from(path.file_name().unwrap_or_default())
}

pub(crate) fn place_pdf(dest: PathBuf, src: &Path, used: &mut Vec<String>) -> PathBuf {
    claim_pdf(dest, src, used)
}

fn claim_pdf(dest: PathBuf, src: &Path, used: &mut Vec<String>) -> PathBuf {
    let parent = dest.parent().unwrap_or(Path::new("")).to_path_buf();
    let stem = dest.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
    let mut name = format!("{stem}.pdf");
    let mut n = 2u32;
    loop {
        let candidate = if parent.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            parent.join(&name)
        };
        let key = candidate.to_string_lossy().to_ascii_lowercase();
        if !used.iter().any(|u| u == &key) && !same_path(&candidate, src) {
            used.push(key);
            return candidate;
        }
        name = format!("{stem} ({n}).pdf");
        n += 1;
    }
}

pub fn dest_pdf(out_dir: &Path, src: &Path, used: &mut Vec<String>) -> PathBuf {
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
    let mut name = format!("{stem}.pdf");
    let mut n = 2u32;
    while used.iter().any(|u| u.eq_ignore_ascii_case(&name)) || same_path(&out_dir.join(&name), src) {
        name = format!("{stem} ({n}).pdf");
        n += 1;
    }
    used.push(name.clone());
    out_dir.join(name)
}

/// 默认写到源文件旁边. 源文件本身已经叫 `.pdf` 时改名, 避免盖掉原件.
pub fn beside_pdf(src: &Path) -> PathBuf {
    let beside = src.with_extension("pdf");
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    if same_path(&beside, src) {
        dest_pdf(dir, src, &mut Vec::new())
    } else {
        beside
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect::<Vec<_>>()
    };
    fold(a) == fold(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn xps(files: &[(&str, &str)]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for (name, body) in files {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn black_rect_becomes_pdf() {
        let bytes = xps(&[
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
            ),
            (
                "FixedDocumentSequence.fdseq",
                r#"<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
            ),
            (
                "Documents/1/FixedDocument.fdoc",
                r#"<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="Pages/1.fpage"/>
</FixedDocument>"#,
            ),
            (
                "Documents/1/Pages/1.fpage",
                r##"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="96" Height="96">
  <Path Fill="#FF000000" Data="F1 M 10,10 L 80,10 L 80,80 L 10,80 Z"/>
  <Path Stroke="#FFFF0000" StrokeThickness="2" Data="M 0,0 L 96,96"/>
</FixedPage>"##,
            ),
        ]);
        let stop = AtomicBool::new(false);
        let (pdf, report) = convert_reader(Cursor::new(bytes), &stop, &mut |_, _| {}).unwrap();
        assert_eq!(report.pages, 1);
        assert!(pdf.starts_with(b"%PDF"));
        assert!(pdf.windows(5).any(|w| w == b"%%EOF"));
        assert!(pdf.len() > 400);
    }

    #[test]
    fn undeclared_prefix_still_converts() {
        let bytes = xps(&[
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
            ),
            (
                "FixedDocumentSequence.fdseq",
                r#"<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
            ),
            (
                "Documents/1/FixedDocument.fdoc",
                r#"<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="Pages/1.fpage"/>
</FixedDocument>"#,
            ),
            (
                "Documents/1/Pages/1.fpage",
                r##"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="96" Height="96">
  <Path Fill="#FF000000" trn:smooth="false" Data="F1 M 10,10 L 80,10 L 80,80 L 10,80 Z"/>
</FixedPage>"##,
            ),
        ]);
        let stop = AtomicBool::new(false);
        let (pdf, report) = convert_reader(Cursor::new(bytes), &stop, &mut |_, _| {}).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.pages, 1);
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[test]
    fn render_transform_is_not_pivoted_on_bounds() {
        let bytes = xps(&[
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
            ),
            (
                "FixedDocumentSequence.fdseq",
                r#"<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
            ),
            (
                "Documents/1/FixedDocument.fdoc",
                r#"<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="Pages/1.fpage"/>
</FixedDocument>"#,
            ),
            (
                "Documents/1/Pages/1.fpage",
                r##"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="96" Height="96">
  <Canvas RenderTransform="2,0,0,2,10,20">
    <Path Fill="#FF000000" Data="F1 M 5,5 L 6,5 L 6,6 L 5,6 Z"/>
  </Canvas>
</FixedPage>"##,
            ),
        ]);
        let stop = AtomicBool::new(false);
        let (pdf, report) = convert_reader(Cursor::new(bytes), &stop, &mut |_, _| {}).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let text = inflate_first_stream(&pdf);
        assert!(text.contains("15 "), "{text}");
        assert!(text.contains("49.5"), "{text}");
    }

    #[test]
    fn glyphs_use_embedded_font() {
        let candidates = [
            r"C:\Windows\Fonts\arial.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/Library/Fonts/Arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ];
        let Some(font_path) = candidates.iter().map(std::path::Path::new).find(|p| p.is_file()) else {
            return;
        };
        let font = std::fs::read(font_path).unwrap();
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            let files = [
                (
                    "_rels/.rels",
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
                ),
                (
                    "FixedDocumentSequence.fdseq",
                    r#"<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
                ),
                (
                    "Documents/1/FixedDocument.fdoc",
                    r#"<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="Pages/1.fpage"/>
</FixedDocument>"#,
                ),
                (
                    "Documents/1/Pages/1.fpage",
                    r##"<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="200" Height="200">
  <Glyphs Fill="#FF000000" FontUri="../Resources/Fonts/arial.ttf" FontRenderingEmSize="32" OriginX="20" OriginY="80" UnicodeString="Hi"/>
</FixedPage>"##,
                ),
            ];
            for (name, body) in files {
                zip.start_file(name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.start_file("Documents/1/Resources/Fonts/arial.ttf", opts).unwrap();
            zip.write_all(&font).unwrap();
            zip.finish().unwrap();
        }
        let stop = AtomicBool::new(false);
        let (pdf, report) = convert_reader(Cursor::new(cursor.into_inner()), &stop, &mut |_, _| {}).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.pages, 1);
        assert!(pdf.starts_with(b"%PDF"));
        assert!(pdf.windows(5).any(|w| w == b"%%EOF"));
        let text = inflate_first_stream(&pdf);
        assert!(text.contains("/ActualText (Hi)"), "{text}");
        assert!(text.contains(" l\n") || text.contains(" c\n"), "{text}");
        assert!(text.contains("\nf\n") || text.ends_with("\nf"), "{text}");
    }

    #[test]
    fn pdf_extension_is_accepted_and_not_overwritten() {
        assert!(is_xps_path(Path::new("score.PDF")));
        assert!(!is_xps_path(Path::new("notes.txt")));
        let src = PathBuf::from("score.pdf");
        let dest = beside_pdf(&src);
        assert_eq!(dest, PathBuf::from("score (2).pdf"));
        let mut used = Vec::new();
        let in_dir = dest_pdf(Path::new("out"), &src, &mut used);
        assert_eq!(in_dir, PathBuf::from("out").join("score.pdf"));
    }

    #[test]
    fn mirror_keeps_relative_directories() {
        let src = Sourced {
            anchor: PathBuf::from("scores"),
            label: None,
            path: PathBuf::from("scores/beethoven/op10/no1.xps"),
        };
        let mut used = Vec::new();
        let dest = mirror_pdf(Path::new("pdf"), &src, &mut used);
        assert_eq!(dest, PathBuf::from("pdf/beethoven/op10/no1.pdf"));
        let other = Sourced {
            anchor: PathBuf::from("scores"),
            label: None,
            path: PathBuf::from("scores/beethoven/op10/no1.oxps"),
        };
        let dest2 = mirror_pdf(Path::new("pdf"), &other, &mut used);
        assert_eq!(dest2, PathBuf::from("pdf/beethoven/op10/no1 (2).pdf"));
        let labeled = Sourced {
            anchor: PathBuf::from("A"),
            label: Some(PathBuf::from("A")),
            path: PathBuf::from("A/sub/a.xps"),
        };
        let dest3 = mirror_pdf(Path::new("pdf"), &labeled, &mut used);
        assert_eq!(dest3, PathBuf::from("pdf/A/sub/a.pdf"));
    }

    #[test]
    fn collect_walks_past_the_old_depth_limit() {
        let root = std::env::temp_dir().join(format!("xps2pdf-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut dir = root.clone();
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
            dir.push(name);
        }
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("piece.xps");
        std::fs::write(&src, b"x").unwrap();
        let found = collect_sourced(std::slice::from_ref(&root));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, src);
        let mut used = Vec::new();
        let dest = mirror_pdf(Path::new("out"), &found[0], &mut used);
        let mut expect = PathBuf::from("out");
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
            expect.push(name);
        }
        expect.push("piece.pdf");
        assert_eq!(dest, expect);
        std::fs::remove_dir_all(&root).ok();
    }

    fn inflate_first_stream(pdf: &[u8]) -> String {
        let length_at = pdf.windows(8).position(|w| w == b"/Length ").unwrap() + 8;
        let mut length = 0usize;
        for b in &pdf[length_at..] {
            if b.is_ascii_digit() {
                length = length * 10 + (*b - b'0') as usize;
            } else {
                break;
            }
        }
        let start = pdf.windows(7).position(|w| w == b"stream\n").unwrap() + 7;
        let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&pdf[start..start + length]).unwrap();
        String::from_utf8(inflated).unwrap()
    }
}
