mod config;
mod convert;
mod error;
mod font;
mod geom;
mod gui;
mod package;
mod parse;
mod pathgeom;
mod pdfout;
mod scene;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicIsize, Ordering};

/// 命令行输出用的控制台句柄. 0 表示没有可写的控制台.
static CONSOLE: AtomicIsize = AtomicIsize::new(0);

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let gui = args.is_empty() || args.iter().any(|a| a == "--gui");
    bind_console(!gui);
    if gui {
        gui::run();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        emit(
            "xps2pdf 把 XPS / OXPS 转成 PDF\n\
             \n\
             xps2pdf.exe                     双击打开窗口\n\
             xps2pdf.com a.xps               在源文件旁边写出 a.pdf\n\
             xps2pdf.com a.xps -o b.pdf      写到指定 PDF\n\
             xps2pdf.com 目录                 递归转换, PDF 写在每个 XPS 旁边\n\
             xps2pdf.com 目录 -o 另一目录      递归转换, 按相同的相对路径写出\n\
             xps2pdf.com 目录 -o 另一目录 -j 2  同时转几个文件",
        );
        return ExitCode::SUCCESS;
    }
    match run_cli(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            emit(&e.to_string());
            ExitCode::from(1)
        }
    }
}

fn run_cli(args: &[String]) -> Result<(), error::Error> {
    let mut inputs = Vec::new();
    let mut out: Option<String> = None;
    let mut jobs_flag: Option<usize> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" || arg == "--output" {
            out = Some(
                iter.next()
                    .cloned()
                    .ok_or_else(|| error::Error::msg("缺少 -o 后面的输出路径"))?,
            );
        } else if arg == "-j" || arg == "--jobs" {
            let n = iter
                .next()
                .ok_or_else(|| error::Error::msg("缺少 -j 后面的并行数"))?;
            let n: usize = n
                .parse()
                .map_err(|_| error::Error::msg(format!("无效的并行数 {n}")))?;
            if n == 0 {
                return Err(error::Error::msg("并行数至少是 1"));
            }
            jobs_flag = Some(n);
        } else if arg.starts_with('-') {
            return Err(error::Error::msg(format!("未知参数 {arg}")));
        } else {
            inputs.push(PathBuf::from(arg));
        }
    }
    let exclude = out.as_ref().and_then(|target| {
        let path = PathBuf::from(target);
        let is_pdf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if is_pdf { None } else { Some(path) }
    });
    let files = convert::collect_excluding(&inputs, exclude.as_deref());
    if files.is_empty() {
        return Err(error::Error::msg("没有 XPS / OXPS / PDF 文件"));
    }
    let explicit_pdf = out.as_ref().and_then(|target| {
        let path = PathBuf::from(target);
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            .then_some(path)
    });
    if explicit_pdf.is_some() && files.len() != 1 {
        return Err(error::Error::msg("多个文件时 -o 需要是目录"));
    }
    let mut used: Vec<String> = files
        .iter()
        .map(|s| s.path.to_string_lossy().to_ascii_lowercase())
        .collect();
    let mut jobs = Vec::new();
    let mut skipped = 0u32;
    for src in &files {
        let dst = if let Some(path) = &explicit_pdf {
            path.clone()
        } else if let Some(dir) = &out {
            convert::mirror_pdf(std::path::Path::new(dir), src, &mut used)
        } else {
            convert::place_pdf(convert::beside_pdf(&src.path), &src.path, &mut used)
        };
        if files.len() > 1 && pdf_done(&dst) {
            skipped += 1;
            continue;
        }
        jobs.push((src.path.clone(), dst));
    }
    if jobs.len() <= 1 {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut failed = 0u32;
        let mut done = skipped;
        for (src, dst) in &jobs {
            match convert::convert_file(src, dst, &stop, |page, total| {
                emit(&format!("{}  {page}/{total}", src.display()));
            }) {
                Ok(report) => {
                    done += 1;
                    emit(&format!(
                        "{} -> {} ({} 页)",
                        src.display(),
                        dst.display(),
                        report.pages
                    ));
                    for w in &report.warnings {
                        emit(&format!("  {w}"));
                    }
                }
                Err(e) => {
                    failed += 1;
                    emit(&format!("{}: {e}", src.display()));
                }
            }
        }
        return finish_batch(files.len(), done, skipped, failed);
    }
    let workers = jobs_flag
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1))
        .clamp(1, jobs.len());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let jobs = std::sync::Arc::new(jobs);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut failed = 0u32;
    let mut done = skipped;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let stop = std::sync::Arc::clone(&stop);
            let jobs = std::sync::Arc::clone(&jobs);
            let next = std::sync::Arc::clone(&next);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= jobs.len() || stop.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let (src, dst) = &jobs[index];
                    let result = convert::convert_file(src, dst, &stop, |_, _| {});
                    if tx.send((src.clone(), dst.clone(), result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        while let Ok((src, dst, result)) = rx.recv() {
            match result {
                Ok(report) => {
                    done += 1;
                    emit(&format!(
                        "{} -> {} ({} 页)",
                        src.display(),
                        dst.display(),
                        report.pages
                    ));
                    for w in &report.warnings {
                        emit(&format!("  {w}"));
                    }
                }
                Err(e) => {
                    failed += 1;
                    emit(&format!("{}: {e}", src.display()));
                }
            }
        }
    });
    finish_batch(files.len(), done, skipped, failed)
}

fn pdf_done(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 64)
}

fn finish_batch(total: usize, done: u32, skipped: u32, failed: u32) -> Result<(), error::Error> {
    if failed > 0 {
        return Err(error::Error::msg(format!("{failed} 个文件没有完成")));
    }
    if total > 1 {
        if skipped > 0 {
            emit(&format!("完成 {done} 个, 其中跳过已有 {skipped} 个"));
        } else {
            emit(&format!("完成 {done} 个"));
        }
    }
    Ok(())
}

fn emit(text: &str) {
    #[cfg(windows)]
    {
        let handle = CONSOLE.load(Ordering::Relaxed) as *mut std::ffi::c_void;
        if !handle.is_null() && console_write(handle, text) {
            return;
        }
    }
    eprintln!("{text}");
}

/// 窗口版 exe 没有自己的控制台. 从终端启动时附着到父控制台, 这样能打印进度, 也不会另外弹一个黑窗口.
fn bind_console(cli: bool) {
    #[cfg(windows)]
    unsafe {
        bind_console_win(cli);
    }
    #[cfg(not(windows))]
    {
        let _ = cli;
    }
}

#[cfg(windows)]
unsafe fn bind_console_win(cli: bool) {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFFFFFF;
    const CP_UTF8: u32 = 65001;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFFFFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFFFFF4;

    if !cli {
        return;
    }
    let mut attached = false;
    if wincon::GetConsoleWindow().is_null() && wincon::AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
        attached = true;
    }
    if wincon::GetConsoleWindow().is_null() {
        return;
    }
    wincon::SetConsoleOutputCP(CP_UTF8);
    let handle = if attached {
        let name = [
            'C' as u16, 'O' as u16, 'N' as u16, 'O' as u16, 'U' as u16, 'T' as u16, '$' as u16, 0,
        ];
        let out = wincon::CreateFileW(
            name.as_ptr(),
            0x40000000,
            0x1 | 0x2,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        );
        let err = wincon::CreateFileW(
            name.as_ptr(),
            0x40000000,
            0x1 | 0x2,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        );
        if !invalid_handle(out) {
            wincon::SetStdHandle(STD_OUTPUT_HANDLE, out);
        }
        if !invalid_handle(err) {
            wincon::SetStdHandle(STD_ERROR_HANDLE, err);
        }
        if invalid_handle(err) { out } else { err }
    } else {
        wincon::GetStdHandle(STD_ERROR_HANDLE)
    };
    if !invalid_handle(handle) {
        CONSOLE.store(handle as isize, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn invalid_handle(handle: *mut std::ffi::c_void) -> bool {
    handle.is_null() || handle as isize == -1
}

#[cfg(windows)]
fn console_write(handle: *mut std::ffi::c_void, text: &str) -> bool {
    let mut line = String::with_capacity(text.len() + 1);
    line.push_str(text);
    if !text.ends_with('\n') {
        line.push('\n');
    }
    unsafe {
        let wide: Vec<u16> = line.encode_utf16().collect();
        let mut written = 0u32;
        if wincon::WriteConsoleW(
            handle,
            wide.as_ptr(),
            wide.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
        {
            return true;
        }
        let bytes = line.as_bytes();
        wincon::WriteFile(
            handle,
            bytes.as_ptr().cast(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
    }
}

#[cfg(windows)]
mod wincon {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn AttachConsole(process_id: u32) -> i32;
        pub fn GetConsoleWindow() -> *mut c_void;
        pub fn GetStdHandle(std_handle: u32) -> *mut c_void;
        pub fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
        pub fn SetConsoleOutputCP(code_page: u32) -> i32;
        pub fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut c_void,
            disposition: u32,
            flags: u32,
            template: *mut c_void,
        ) -> *mut c_void;
        pub fn WriteConsoleW(
            handle: *mut c_void,
            buffer: *const u16,
            chars: u32,
            written: *mut u32,
            reserved: *mut c_void,
        ) -> i32;
        pub fn WriteFile(
            handle: *mut c_void,
            buffer: *const c_void,
            bytes: u32,
            written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
}

pub fn ui_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "PingFang SC"
    } else if cfg!(windows) {
        "Microsoft YaHei UI"
    } else {
        "sans-serif"
    }
}
