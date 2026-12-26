use std::{
  env,
  ffi::OsStr,
  fs::{self, File},
  io::{Error, ErrorKind, Result, Seek, SeekFrom, Write, copy},
  path::{Path, PathBuf},
  process::Command,
};

use sha256::try_digest;
use tempfile::{tempdir, tempdir_in};
use win_appimg::{
  dwarfs_enc, include_lang,
  payload::{PayloadData, hash_file, show_length},
  runtime_versions::{DWARFS_HASH, DWARFS_URL, OVLFS_HASH, OVLFS_URL, WINFSP_HASH, WINFSP_URL},
};
use zerompk::to_msgpack_vec;

include_lang!();

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// 安装 / 卸载脚本公共头部，切换到脚本所在目录并使用 UTF-8 代码页
const CMD_HEAD: &str = r#"@echo off
chcp 65001
cd /d "%~dp0""#;
/// 安装脚本：静默安装 WinFsp 并把附带的 exe 复制到其 `bin` 目录
const INSTALL_CMD: &str = r#"
msiexec /qr /log "%~dp0\install.log" /i "winfsp.msi" ADDLOCAL=F.Developer && (
if exist "C:\Program Files (x86)\WinFsp\bin\" (
  copy /y *.exe "C:\Program Files (x86)\WinFsp\bin\"
) else if exist "C:\Program Files\WinFsp\bin\" (
  copy /y *.exe "C:\Program Files\WinFsp\bin\"
) else (
  echo Not found WinFsp path
  exit 2
)) >> "%~dp0\install.log" 2>&1 || exit !errorlevel!"#;
/// 卸载脚本：静默卸载 WinFsp 并删除其安装目录
const UNINSTALL_CMD: &str = r#"
msiexec /qr /log "%~dp0\install.log" /x "winfsp.msi" && (
if exist "C:\Program Files (x86)\WinFsp\" (
  rd /s /q "C:\Program Files (x86)\WinFsp\"
) else if exist "C:\Program Files\WinFsp\" (
  rd /s /q "C:\Program Files\WinFsp\"
)) >> "%~dp0\install.log" 2>&1 || exit !errorlevel!"#;

/// 下载 `url` 到 `path` 并校验 SHA256
///
/// 返回 `Ok(true)` 表示文件已存在且校验通过（使用缓存），`Ok(false)` 表示本次重新下载。
/// 校验失败时删除已下载的文件并返回错误。
fn download_file(url: &str, path: &Path, hash: &str) -> Result<bool> {
  if Path::new(path).exists() {
    if hash == try_digest(path)? {
      return Ok(true);
    } else {
      fs::remove_file(path)?
    }
  }

  // 同一文件系统内暂存，校验通过后才发布到缓存路径。
  let scratch = tempdir_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
  let staged = scratch.path().join("download");
  println!("--> {}: {} {}", m!(DownloadFile), path.display(), url);
  match Command::new("curl")
    .args([
      "--fail",
      "--location",
      "--connect-timeout",
      "15",
      "--max-time",
      "180",
      "--retry",
      "2",
      "--retry-connrefused",
      "--output",
    ])
    .arg(&staged)
    .arg(url)
    .status()
  {
    Ok(s) if s.success() => {}
    Ok(s) => {
      let kind = if s.code() == Some(28) {
        ErrorKind::TimedOut
      } else {
        ErrorKind::Other
      };
      return Err(Error::new(kind, m!(DownloadError, s)));
    }
    Err(e) => {
      return Err(Error::new(e.kind(), m!(StartCurlError, e)));
    }
  }

  if hash != try_digest(&staged)? {
    return Err(Error::new(
      ErrorKind::ConnectionAborted,
      m!(HashVerifyFailed),
    ));
  }
  fs::rename(staged, path)?;
  Ok(false)
}

/// 下载并打包依赖到 `path/depend.dwarfs`，返回该镜像路径
///
/// 所有下载文件都已缓存且镜像已存在时直接复用，否则重新下载、解压并打包。
fn get_depend(path: &Path) -> Result<PathBuf> {
  let output_path = path.join("depend.dwarfs");
  println!("=> {}: {}", m!(BuildFile), output_path.display());
  let temp_path = tempdir()?;

  let winfsp_path = path.join("winfsp.msi");
  let dwarfs_path = path.join("dwarfs.7z");
  let ovlfs_path = path.join("ovlfs.exe");
  // download_file 返回 true 表示命中缓存；三者全部命中且镜像已存在才能跳过打包
  if ![
    download_file(WINFSP_URL, &winfsp_path, WINFSP_HASH)?,
    download_file(DWARFS_URL, &dwarfs_path, DWARFS_HASH)?,
    download_file(OVLFS_URL, &ovlfs_path, OVLFS_HASH)?,
  ]
  .contains(&false)
    && output_path.exists()
  {
    println!("--> {}", m!(UseCache));
    return Ok(output_path);
  }

  println!("--> {}: {}", m!(ExtractFile), dwarfs_path.display());
  let dwarfs_temp_path = temp_path.path().join("dwarfs");
  match Command::new("7z")
    .args([
      "e",
      &dwarfs_path.to_string_lossy(),
      &format!("-o{}", dwarfs_temp_path.display()),
      "-y",
    ])
    .status()
  {
    Ok(s) if s.success() => {}
    Ok(s) => {
      return Err(Error::new(
        ErrorKind::ConnectionRefused,
        m!(ExtractError, s),
      ));
    }
    Err(e) => {
      return Err(Error::new(e.kind(), m!(Start7zError, e)));
    }
  }

  let depend_path = temp_path.path().join("depend");
  fs::create_dir_all(&depend_path)?;
  fs::copy(winfsp_path, depend_path.join("winfsp.msi"))?;
  fs::rename(
    dwarfs_temp_path.join("dwarfs.exe"),
    depend_path.join("dwarfs.exe"),
  )?;
  fs::copy(ovlfs_path, depend_path.join("ovlfs.exe"))?;
  fs::write(
    depend_path.join("install.cmd"),
    format!("{CMD_HEAD}{INSTALL_CMD}"),
  )?;
  fs::write(
    depend_path.join("uninstall.cmd"),
    format!("{CMD_HEAD}{UNINSTALL_CMD}"),
  )?;

  println!("--> {}: {}", m!(PackFile), depend_path.display());
  dwarfs_enc::Packer::from(
    &depend_path,
    File::create(&output_path)?,
    dwarfs_enc::CompressParam::Zstd(22),
  )?
  .finish()
  .inspect_err(|_| {
    let _ = fs::remove_file(&output_path);
  })?;

  Ok(output_path)
}

/// 把依赖与启动程序追加到 `source_path`，并把信息偏移写回其 `.payload` 段
///
/// 处理完成后会删除原始的 `source_path`，输出文件名为 `win-appimg-<原名>`。
#[cfg(any(feature = "cli", feature = "gui"))]
fn handle(
  source_path: &Path,
  launcher_file: &mut File,
  launcher_length: u64,
  launcher_hash: u64,
  depend_file: &mut File,
  depend_length: u64,
  depend_hash: u64,
) -> Result<()> {
  use win_appimg::payload::Payload;

  let output_path = source_path.with_file_name(format!(
    "{}-{}",
    env!("CARGO_PKG_NAME"),
    source_path.file_name().unwrap_or(OsStr::new("")).display()
  ));
  println!("=> {}: {}", m!(BuildFile), output_path.display());
  let mut source_file = File::open(source_path)?;
  let source_length = source_file.metadata()?.len();

  #[cfg(windows)]
  let source_payload = win_appimg::payload::find_pe_offset(
    &editpe::Image::parse_reader(&mut source_file)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadProgramError, e)))?,
  )?;
  #[cfg(not(windows))]
  let source_payload = win_appimg::payload::find_offset(&mut source_file)?;

  let mut file = File::create(&output_path)?;
  source_file.seek(SeekFrom::Start(0))?;
  copy(&mut source_file, &mut file)?;

  file.seek(SeekFrom::End(0))?;
  println!("--> {} {}", m!(WriteDepend), show_length(depend_length));
  depend_file.seek(SeekFrom::Start(0))?;
  copy(depend_file, &mut file)?;

  println!("--> {} {}", m!(WriteProgram), show_length(launcher_length));
  launcher_file.seek(SeekFrom::Start(0))?;
  copy(launcher_file, &mut file)?;

  let payload = Payload {
    depend: PayloadData {
      offset: source_length,
      length: depend_length,
      hash: depend_hash,
    },
    launcher: PayloadData {
      offset: source_length + depend_length,
      length: launcher_length,
      hash: launcher_hash,
    },
  };
  let payload_bytes = to_msgpack_vec(&payload)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(InfoSerializeError, e)))?;
  let payload_offset = payload.launcher.offset + payload.launcher.length;
  let payload_length = payload_bytes.len() as u64;
  println!(
    "--> {} {}: {:?}",
    m!(WriteInfo),
    show_length(payload_length),
    payload
  );
  file.write_all(&payload_bytes)?;

  println!(
    "--> {} {}: {}",
    m!(WriteInfoOffset),
    source_payload,
    payload_offset
  );
  file.seek(SeekFrom::Start(source_payload))?;
  file.write_all(&payload_offset.to_le_bytes())?;
  file.write_all(&payload_length.to_le_bytes())?;

  file.flush()?;
  fs::remove_file(source_path)?;

  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = file.metadata()?.permissions();
    perms.set_mode(perms.mode() | 0o111);
    file.set_permissions(perms)?;
  }

  println!(
    "=> {} {}: {}",
    m!(ProcessComplete),
    show_length(file.metadata()?.len()),
    output_path.display()
  );
  Ok(())
}

/// 构建 `cli`、`gui` 与 `depend`：把依赖包、启动程序追加到目标二进制之后
///
/// 依赖包缺失时会先下载、解压并打包，产物名为 `win-appimg-<原名>`。
fn main() -> Result<()> {
  init_lang();
  let current_exe = env::current_exe()?;
  let output_path = current_exe.parent().unwrap_or(Path::new("."));

  #[cfg(windows)]
  let launcher_path = output_path.join("launcher.exe");
  #[cfg(not(windows))]
  let launcher_path = env::args()
    .nth(1)
    .map_or(output_path.join("launcher.exe"), PathBuf::from);

  if !launcher_path.exists() {
    return Err(Error::new(
      ErrorKind::NotFound,
      m!(NotFoundFile, launcher_path.display()),
    ));
  }

  #[cfg(feature = "cli")]
  let cli_path = {
    #[cfg(windows)]
    let p = output_path.join("cli.exe");
    #[cfg(not(windows))]
    let p = output_path.join("cli");
    if !p.exists() {
      return Err(Error::new(
        ErrorKind::NotFound,
        m!(NotFoundFile, p.display()),
      ));
    }
    p
  };

  #[cfg(any(feature = "cli", feature = "gui", feature = "depend"))]
  let (mut depend_file, depend_length, depend_hash) = {
    let depend_path = get_depend(output_path.parent().unwrap_or(Path::new(".")))?;
    let mut depend_file = File::open(depend_path)?;
    let depend_length = depend_file.metadata()?.len();
    let depend_hash = hash_file(&mut depend_file)?;
    (depend_file, depend_length, depend_hash)
  };

  #[cfg(any(feature = "cli", feature = "gui"))]
  let (mut launcher_file, launcher_length, launcher_hash) = {
    let mut f = File::open(&launcher_path)?;
    let len = f.metadata()?.len();
    let hash = hash_file(&mut f)?;
    (f, len, hash)
  };

  #[cfg(feature = "cli")]
  handle(
    &cli_path,
    &mut launcher_file,
    launcher_length,
    launcher_hash,
    &mut depend_file,
    depend_length,
    depend_hash,
  )?;

  #[cfg(feature = "gui")]
  {
    #[cfg(windows)]
    let gui_path = output_path.join("gui.exe");
    #[cfg(not(windows))]
    let gui_path = output_path.join("gui");
    // 部分基准脚本只按需编译 `--bin cli --bin depend`，仅在 gui 产物存在时追加载体
    if gui_path.exists() {
      handle(
        &gui_path,
        &mut launcher_file,
        launcher_length,
        launcher_hash,
        &mut depend_file,
        depend_length,
        depend_hash,
      )?;
    }
  }

  #[cfg(feature = "depend")]
  handle_depend(
    &output_path.join("depend.exe"),
    &mut depend_file,
    depend_length,
    depend_hash,
  )?;
  Ok(())
}

/// 把依赖包追加到 `source_path`，并把信息偏移写回其 `.payload` 段
///
/// 与 [`handle`] 不同，这里只追加依赖包，输出文件名为 `win-appimg-<原名>`。
#[cfg(feature = "depend")]
fn handle_depend(
  source_path: &Path,
  depend_file: &mut File,
  depend_length: u64,
  depend_hash: u64,
) -> Result<()> {
  let output_path = source_path.with_file_name(format!(
    "{}-{}",
    env!("CARGO_PKG_NAME"),
    source_path.file_name().unwrap_or(OsStr::new("")).display()
  ));
  println!("=> {}: {}", m!(BuildFile), output_path.display());

  let mut source_file = File::open(source_path)?;
  let source_length = source_file.metadata()?.len();

  let source_payload = win_appimg::payload::find_pe_offset(
    &editpe::Image::parse_reader(&mut source_file)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadProgramError, e)))?,
  )?;

  let mut file = File::create(&output_path)?;
  source_file.seek(SeekFrom::Start(0))?;
  copy(&mut source_file, &mut file)?;

  println!("--> {} {}", m!(WriteDepend), show_length(depend_length));
  depend_file.seek(SeekFrom::Start(0))?;
  copy(depend_file, &mut file)?;

  let payload = PayloadData {
    offset: source_length,
    length: depend_length,
    hash: depend_hash,
  };
  let payload_bytes = to_msgpack_vec(&payload)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(InfoSerializeError, e)))?;
  let payload_offset = source_length + payload.length;
  let payload_length = payload_bytes.len() as u64;
  println!(
    "--> {} {}: {:?}",
    m!(WriteInfo),
    show_length(payload_length),
    payload
  );
  file.write_all(&payload_bytes)?;

  println!(
    "--> {} {}: {}",
    m!(WriteInfoOffset),
    source_payload,
    payload_offset
  );
  file.seek(SeekFrom::Start(source_payload))?;
  file.write_all(&payload_offset.to_le_bytes())?;
  file.write_all(&payload_length.to_le_bytes())?;

  file.flush()?;

  println!(
    "=> {} {}: {}",
    m!(ProcessComplete),
    show_length(file.metadata()?.len()),
    output_path.display()
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
  };

  const HELLO_HASH: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

  fn serve(replies: Vec<&'static str>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/asset", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
      let deadline = Instant::now() + Duration::from_secs(10);
      for reply in replies {
        let mut stream = loop {
          match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
              thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("未收到预期的下载请求: {err}"),
          }
        };
        stream.set_nonblocking(false).unwrap();
        stream
          .set_read_timeout(Some(Duration::from_secs(3)))
          .unwrap();
        let mut reader = BufReader::new(&mut stream);
        loop {
          let mut line = String::new();
          if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
          }
        }
        stream.write_all(reply.as_bytes()).unwrap();
      }
    });
    (url, worker)
  }

  #[test]
  fn dependency_download_retries_transient_http_and_keeps_verified_cache() {
    let root = tempdir().unwrap();
    let path = root.path().join("asset");
    let (url, server) = serve(vec![
      "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    ]);
    assert!(!download_file(&url, &path, HELLO_HASH).unwrap());
    server.join().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"hello");
    assert!(download_file(&url, &path, HELLO_HASH).unwrap());
  }

  #[test]
  fn dependency_download_does_not_publish_bad_hash() {
    let root = tempdir().unwrap();
    let path = root.path().join("asset");
    let (url, server) = serve(vec![
      "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops",
    ]);
    assert_eq!(
      download_file(&url, &path, HELLO_HASH).unwrap_err().kind(),
      ErrorKind::ConnectionAborted
    );
    server.join().unwrap();
    assert!(!path.exists());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
  }
}
