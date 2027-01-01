use super::{Bulk, Handle, Upload, forward};
use std::sync::{Arc, Weak};

// Pasted and dropped files: SFTP on the current connection, into a fresh
// private folder so the files keep their own names.
pub(super) async fn upload(handle: Arc<Handle>, bulk: Bulk, upload: Upload, owner: Weak<()>) -> Result<Vec<String>, String> {
    use russh_sftp::client::SftpSession;
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use crate::clipboard::{Image, dib_to_png};
    const CHUNK: usize = 256 * 1024;
    let connected = || (owner.strong_count() != 0).then_some(()).ok_or("session ended");
    connected()?;
    let ch = handle.channel_open_session().await.map_err(|e| e.to_string())?;
    ch.request_subsystem(true, "sftp").await.map_err(|e| e.to_string())?;
    // Pace the actual channel writes, including pipelined SFTP requests.
    let (sftp_io, stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(forward(stream, ch, bulk));
    let sftp = SftpSession::new(sftp_io).await.map_err(|e| e.to_string())?;
    let mut dir = String::new();
    for attempt in 0.. {
        dir = format!("/tmp/upload-{:08x}", rand_u32());
        match sftp.create_dir(&dir).await {
            Ok(()) => break,
            Err(e) if attempt >= 4 => return Err(e.to_string()),
            Err(_) => {} // name taken, most likely
        }
    }
    let mut private = FileAttributes::empty();
    private.permissions = Some(0o700);
    let mut paths = Vec::new();
    let result: Result<(), String> = async {
        sftp.set_metadata(&dir, private).await.map_err(|e| e.to_string())?;
        let create = async |name: String| {
            connected()?;
            let path = format!("{dir}/{name}");
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(0o600);
            let flags = OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE;
            let file = sftp.open_with_flags_and_attributes(&path, flags, attrs).await.map_err(|e| e.to_string())?;
            Ok::<_, String>((path, file))
        };
        match upload {
            Upload::Files(files) => {
                let mut names = std::collections::HashSet::new();
                let copy = async |file: &std::path::Path, name: String, created: &mut Option<String>| {
                    let mut src = tokio::fs::File::open(file).await.map_err(|e| format!("{name}: {e}"))?;
                    let (path, mut dst) = create(name).await?;
                    *created = Some(path);
                    let mut buf = vec![0; CHUNK];
                    loop {
                        connected()?;
                        let n = src.read(&mut buf).await.map_err(|e| e.to_string())?;
                        if n == 0 { break; }
                        dst.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
                    }
                    dst.shutdown().await.map_err(|e| e.to_string())
                };
                // Overlap small files' open/write/close round trips. Finish
                // the batch even on failure so cleanup knows every path we
                // created, and keep paths in clipboard order.
                for batch in files.chunks(4) {
                    let mut created = vec![None; batch.len()];
                    let mut tasks = Vec::new();
                    for (file, slot) in batch.iter().zip(&mut created) {
                        tasks.push(copy(file, upload_name(file, &mut names)?, slot));
                    }
                    let results = futures_util::future::join_all(tasks).await;
                    paths.extend(created.into_iter().flatten());
                    for result in results {
                        result?;
                    }
                }
            }
            Upload::Image(image) => {
                let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
                let png = match image {
                    Image::Png(bytes) => bytes,
                    Image::Dib(bytes) => tokio::task::spawn_blocking(move || dib_to_png(&bytes)).await
                        .map_err(|e| e.to_string())?.ok_or("unsupported clipboard bitmap")?,
                };
                let (path, mut dst) = create(format!("pasted-{ms}-0.png")).await?;
                paths.push(path);
                for chunk in png.chunks(CHUNK) {
                    connected()?;
                    dst.write_all(chunk).await.map_err(|e| e.to_string())?;
                }
                dst.shutdown().await.map_err(|e| e.to_string())?;
            }
        }
        connected()?;
        Ok(())
    }.await;
    if result.is_err() {
        // A multi-file paste is all or nothing. Only remove files we created.
        for path in &paths {
            let _ = sftp.remove_file(path).await;
        }
        let _ = sftp.remove_dir(dir).await;
    }
    let _ = sftp.close().await;
    result.map(|_| paths)
}

// Keep paths shell-safe and disambiguate both identical and sanitized names.
fn upload_name(file: &std::path::Path, used: &mut std::collections::HashSet<String>) -> Result<String, String> {
    let base = file.file_name().ok_or("invalid file name")?.to_string_lossy();
    let mut name: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if name.chars().all(|c| c == '.') {
        name = "file".into();
    }
    if used.insert(name.clone()) {
        return Ok(name);
    }
    let dot = name.rfind('.').filter(|&i| i > 0).unwrap_or(name.len());
    let (stem, ext) = name.split_at(dot);
    for n in 2.. {
        let candidate = format!("{stem}-{n}{ext}");
        if used.insert(candidate.clone()) {
            return Ok(candidate);
        }
    }
    unreachable!()
}

#[test]
fn upload_paths_are_unique_after_sanitizing() {
    let mut names = std::collections::HashSet::new();
    let mut name = |p: &str| upload_name(std::path::Path::new(p), &mut names).unwrap();
    assert_eq!(name("a/a b.txt"), "a_b.txt");
    assert_eq!(name("b/a b.txt"), "a_b-2.txt");
    assert_eq!(name("a_b.txt"), "a_b-3.txt");
    assert_eq!(name(".env"), ".env");
    assert_eq!(name(".env"), ".env-2");
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), 4, 2) };
    u32::from_le_bytes(b)
}
