use std::{
  cmp::min,
  fs::File,
  io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write, sink},
  path::Path,
  ptr::read_volatile,
};

use crate::{dwarfs, include_lang};
use editpe::Image;
use xxhash_rust::xxh3::Xxh3Default;
use zerompk::{FromMessagePack, ToMessagePack, from_msgpack};

include_lang!();

/// 一段内嵌数据的位置与校验信息
#[derive(Clone, Copy, Debug, PartialEq, Eq, ToMessagePack, FromMessagePack)]
pub struct PayloadData {
  /// 数据在文件中的起始偏移
  pub offset: u64,
  /// 数据长度
  pub length: u64,
  /// 数据内容的 xxh3 摘要
  pub hash: u64,
}

/// 构建期写入的信息，描述 `cli` 自身携带的依赖包与启动程序
#[derive(Clone, Copy, Debug, PartialEq, Eq, ToMessagePack, FromMessagePack)]
pub struct Payload {
  /// 依赖包（WinFsp + DwarFS + OverlayFS）
  pub depend: PayloadData,
  /// 启动程序 `launcher.exe`
  pub launcher: PayloadData,
}

/// 可写层的存储方式
#[derive(Clone, Copy, Debug, Default, ToMessagePack, FromMessagePack, PartialEq, Eq)]
pub enum WritableType {
  /// 只读，不使用可写层
  #[default]
  None,
  /// 保存在程序同目录的 `.data` 文件夹
  Save,
  /// 保存在临时文件夹，程序退出后丢弃
  Temp,
  /// 保存在内存文件系统
  Memory,
}

/// 运行期读取的信息，描述一个已打包应用镜像的启动方式
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherPayload {
  /// 依赖包
  pub depend: PayloadData,
  /// 应用镜像
  pub image: PayloadData,

  /// 启动程序路径，相对路径相对镜像挂载点解析
  pub exe_path: String,
  /// 启动程序固定参数，运行时传入的参数会追加在其后
  ///
  /// 其中的 `{}` 会在启动时替换为应用根目录，详见 [`crate::format_args`]；
  /// 运行时追加的参数不做替换。
  pub exe_args: Vec<String>,
  /// 工作目录，相对路径相对镜像挂载点解析
  pub exe_workdir: Option<String>,

  /// 为 `true` 时启动镜像外部的原始路径，不使用镜像内的程序
  pub exe_external: bool,
  /// 启动后在该秒数内退出则视为启动失败，为 0 时不检查
  pub exe_started_time: u16,
  /// 为 `true` 时显示控制台窗口
  pub exe_console: bool,

  /// 可写层的存储方式
  pub exe_writable: WritableType,

  /// 为 `true` 时在启动前检查是否已有另一个实例在运行，若存在则阻止重复启动
  pub exe_single_instance: bool,
}

impl ToMessagePack for LauncherPayload {
  fn write<W: zerompk::Write>(&self, writer: &mut W) -> core::result::Result<(), zerompk::Error> {
    // 未启用单实例时保持 9 元数组格式以向后兼容旧版载体；启用时写出第 10 个布尔元素
    let len = if self.exe_single_instance { 10 } else { 9 };
    writer.write_array_len(len)?;
    self.depend.write(writer)?;
    self.image.write(writer)?;
    self.exe_path.write(writer)?;
    self.exe_args.write(writer)?;
    self.exe_workdir.write(writer)?;
    self.exe_external.write(writer)?;
    self.exe_started_time.write(writer)?;
    self.exe_console.write(writer)?;
    self.exe_writable.write(writer)?;
    if self.exe_single_instance {
      self.exe_single_instance.write(writer)?;
    }
    Ok(())
  }
}

impl<'de> FromMessagePack<'de> for LauncherPayload {
  fn read<R: zerompk::Read<'de>>(reader: &mut R) -> core::result::Result<Self, zerompk::Error> {
    reader.increment_depth()?;
    let res = (|| {
      let len = reader.read_array_len()?;
      if len != 9 && len != 10 {
        return Err(zerompk::Error::ArrayLengthMismatch {
          expected: 10,
          actual: len,
        });
      }
      let depend = PayloadData::read(reader)?;
      let image = PayloadData::read(reader)?;
      let exe_path = String::read(reader)?;
      let exe_args = Vec::<String>::read(reader)?;
      let exe_workdir = Option::<String>::read(reader)?;
      let exe_external = bool::read(reader)?;
      let exe_started_time = u16::read(reader)?;
      let exe_console = bool::read(reader)?;
      let exe_writable = WritableType::read(reader)?;
      let exe_single_instance = if len == 10 {
        bool::read(reader)?
      } else {
        false
      };
      Ok(Self {
        depend,
        image,
        exe_path,
        exe_args,
        exe_workdir,
        exe_external,
        exe_started_time,
        exe_console,
        exe_writable,
        exe_single_instance,
      })
    })();
    reader.decrement_depth();
    res
  }
}

/// 将 Windows 路径规范化为大小写不敏感、无扩展路径前缀（`\\?\` / `\\?\UNC\`）的统一键串
pub fn normalize_windows_path_key(raw: &str) -> String {
  let slash_norm = raw.trim().replace('/', "\\");
  let stripped = if slash_norm.len() >= 8 && slash_norm[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
    format!(r"\\{}", &slash_norm[8..])
  } else if let Some(rest) = slash_norm.strip_prefix(r"\\?\") {
    rest.to_string()
  } else {
    slash_norm
  };
  let trimmed = if stripped.len() > 3 {
    stripped.trim_end_matches('\\')
  } else {
    &stripped
  };
  trimmed.chars().flat_map(|c| c.to_lowercase()).collect()
}

impl LauncherPayload {
  /// 计算单实例检测所使用的当前会话命名互斥体列表（按字典序去重排列）
  ///
  /// 同时锁定两把互斥体：
  /// 1. `Local\WinAppImg.Image.<hash>`：基于内嵌镜像摘要与启动命令计算，阻止同一打包产物在不同目录的副本同时运行；
  /// 2. `Local\WinAppImg.Path.<hash>`：基于当前可执行文件规范化路径计算，阻止运行中被重命名替换的新旧版本同时读写同一目录（如 `.data` 可写层）。
  pub fn single_instance_mutex_names(&self, host_exe_path: &str) -> Vec<String> {
    let mut img_hasher = Xxh3Default::new();
    img_hasher.update(b"win-appimg:single-instance:image:v1\0");
    img_hasher.update(&self.image.length.to_le_bytes());
    img_hasher.update(&self.image.hash.to_le_bytes());
    img_hasher.update(&[u8::from(self.exe_external)]);
    let norm_exe = normalize_windows_path_key(&self.exe_path);
    img_hasher.update(&(norm_exe.len() as u64).to_le_bytes());
    img_hasher.update(norm_exe.as_bytes());
    img_hasher.update(&(self.exe_args.len() as u64).to_le_bytes());
    for arg in &self.exe_args {
      img_hasher.update(&(arg.len() as u64).to_le_bytes());
      img_hasher.update(arg.as_bytes());
    }
    let image_mutex = format!(r"Local\WinAppImg.Image.{:016x}", img_hasher.digest());

    let mut names = vec![image_mutex];
    let norm_host = normalize_windows_path_key(host_exe_path);
    if !norm_host.is_empty() {
      let mut path_hasher = Xxh3Default::new();
      path_hasher.update(b"win-appimg:single-instance:path:v1\0");
      path_hasher.update(norm_host.as_bytes());
      names.push(format!(
        r"Local\WinAppImg.Path.{:016x}",
        path_hasher.digest()
      ));
    }
    names.sort();
    names.dedup();
    names
  }
}

/// 与 `.payload` 段内占位符对应的 `offset` + `length` 结构
///
/// 构建时由 `post_build` 把占位符替换为真实的信息偏移与长度。
#[repr(C)]
struct PayloadOffset {
  /// 信息在文件中的起始偏移
  offset: u64,
  /// 信息长度
  length: u64,
}

/// `.payload` 段中的占位符，长度必须正好为 16 字节（两个 `u64`）
///
/// 中间的分隔符是私有区字符 `U+F05F`，正常情况下不会出现在可执行文件里，
/// 因此可以按字节搜索定位占位符而不易误命中。
pub const PAYLOAD_PLACEHOLDER: &[u8] = "PAYLOAD\u{F05F}OFFSET".as_bytes();

/// 放在自身 `.payload` 段里的占位数据，构建后期会被替换为真实的信息偏移与长度
///
/// 初值与 [`PAYLOAD_PLACEHOLDER`] 的字节完全一致，
/// 因此 `post_build` 可以按字节搜索定位到这两个 `u64` 并回填。
#[cfg_attr(target_os = "windows", unsafe(link_section = ".payload"))]
static PAYLOAD_OFFSET: PayloadOffset = {
  let mut offset = [0u8; 8];
  let mut length = [0u8; 8];
  let mut i = 0;
  while i < 8 {
    offset[i] = PAYLOAD_PLACEHOLDER[i];
    i += 1;
  }
  while i < 16 {
    length[i - 8] = PAYLOAD_PLACEHOLDER[i];
    i += 1;
  }
  PayloadOffset {
    offset: u64::from_le_bytes(offset),
    length: u64::from_le_bytes(length),
  }
};

/// 从自身可执行文件的 `.payload` 段读取信息偏移，并反序列化为 `T`
///
/// 信息偏移超过文件长度或信息不是合法的 MessagePack 数据时返回错误。
pub fn get_payload<T: for<'a> FromMessagePack<'a>>(file: &mut File) -> Result<T> {
  let file_length = file.metadata()?.len();
  let payload_offset = unsafe { read_volatile(&PAYLOAD_OFFSET) };

  if file_length < payload_offset.offset
    || payload_offset.length > file_length - payload_offset.offset
  {
    return Err(Error::new(
      ErrorKind::InvalidData,
      m!(
        InvalidPayloadLength,
        file_length,
        payload_offset.offset,
        payload_offset.length
      ),
    ));
  }

  file.seek(SeekFrom::Start(payload_offset.offset))?;
  let mut data = vec![0u8; payload_offset.length as usize];
  file.read_exact(&mut data)?;

  from_msgpack(&data)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(PayloadDeserializeError, e)))
}

/// 在 PE 镜像中查找 `.payload` 段的文件偏移
///
/// 不存在该段时返回 `ErrorKind::NotFound`。
pub fn find_pe_offset(image: &Image) -> Result<u64> {
  for i in image.section_table().iter() {
    if i.name().as_deref() == Some(".payload") {
      return Ok(i.pointer_to_raw_data as u64);
    }
  }
  Err(Error::new(ErrorKind::NotFound, m!(PayloadOffsetNotFound)))
}

/// 在文件中查找 `PAYLOAD_PLACEHOLDER` 的文件偏移
///
/// 不存在该段时返回 `ErrorKind::NotFound`。
pub fn find_offset(file: &mut File) -> Result<u64> {
  let mut data = Vec::new();
  file.read_to_end(&mut data)?;
  data
    .windows(PAYLOAD_PLACEHOLDER.len())
    .position(|x| x == PAYLOAD_PLACEHOLDER)
    .map_or(
      Err(Error::new(ErrorKind::NotFound, m!(PayloadOffsetNotFound))),
      |pos| Ok(pos as u64),
    )
}

/// 默认读写缓冲大小。
///
/// 可根据场景调整：
/// - NVMe / 本地 SSD: 256 KiB ~ 1 MiB
/// - HDD: 1 MiB 左右通常不错
/// - 网络存储 / 对象存储下载流: 可适当增大
pub const DEFAULT_BUF_SIZE: usize = 1024 * 1024;

/// 从 `reader` 读取 `length` 字节并计算 xxh3 摘要，返回摘要值
///
/// 读取过程中提前遇到 EOF 时返回 `ErrorKind::UnexpectedEof`；
/// `length` 为 0 时不读取任何数据，返回空输入的摘要。
pub fn hash_read<R: Read>(reader: R, length: u64) -> Result<u64> {
  copy_and_hash(reader, sink(), length)
}

/// 从 `reader` 向 `writer` 复制恰好 `length` 字节，同时计算这些字节的 xxh3 摘要。
///
/// 不读取范围以外的数据。提前到达 EOF 时返回 `ErrorKind::UnexpectedEof`，
/// 其余读写错误原样返回，失败时目标可能已写入部分数据。
pub fn copy_and_hash<R: Read, W: Write>(mut reader: R, mut writer: W, length: u64) -> Result<u64> {
  let mut hasher = Xxh3Default::new();
  // 缓冲区不超过待读取长度，避免为小数据也分配整个默认缓冲
  let mut buf = vec![0u8; min(DEFAULT_BUF_SIZE as u64, length) as usize];
  let mut remaining = length;

  while remaining > 0 {
    let max = min(buf.len() as u64, remaining) as usize;
    let n = reader.read(&mut buf[..max])?;

    if n == 0 {
      return Err(Error::new(
        ErrorKind::UnexpectedEof,
        m!(HashError, show_length(length), show_length(remaining)),
      ));
    }

    writer.write_all(&buf[..n])?;
    hasher.update(&buf[..n]);
    remaining -= n as u64;
  }

  Ok(hasher.digest())
}

/// 计算整个文件的 xxh3 摘要，会先把文件指针回绕到开头
pub fn hash_file(file: &mut File) -> Result<u64> {
  let length = file.metadata()?.len();
  file.seek(SeekFrom::Start(0))?;
  hash_read(file, length)
}

/// 校验 `[offset, offset + length)` 落在文件大小之内
///
/// `offset` 越界返回 `ErrorKind::InvalidInput`，`offset + length` 越界返回 `ErrorKind::UnexpectedEof`。
fn validate_file_range(file: &File, offset: u64, length: u64) -> Result<()> {
  let file_len = file.metadata()?.len();
  if offset > file_len {
    return Err(Error::new(
      ErrorKind::InvalidInput,
      m!(OffsetBeyondFile, offset, file_len),
    ));
  }
  if length > file_len - offset {
    return Err(Error::new(
      ErrorKind::UnexpectedEof,
      m!(RangeBeyondFile, offset, length, file_len),
    ));
  }
  Ok(())
}

/// 把字节数格式化为人类可读的字符串，如 `1.50 MiB`
///
/// 使用 1024 进制，不足 1 KiB 时以 `B` 为单位且不带小数。
pub fn show_length(length: u64) -> String {
  const UNITS: &[&str] = &["B", "K", "M", "G", "T", "P", "E"];
  let mut length_f = length as f64;
  let mut i = 0;
  while length_f >= 1024.0 && i < UNITS.len() - 1 {
    length_f /= 1024.0;
    i += 1;
  }
  if i == 0 {
    format!("{} {}", length, UNITS[i])
  } else {
    format!("{:.2} {}iB", length_f, UNITS[i])
  }
}

impl PayloadData {
  /// 校验 `file` 中本段数据的摘要是否与 `self.hash` 一致
  ///
  /// 返回 `Ok(false)` 表示数据不匹配，`Err` 表示无法读取该区间。
  pub fn hash(&self, file: &mut File) -> Result<bool> {
    validate_file_range(file, self.offset, self.length)?;
    file.seek(SeekFrom::Start(self.offset))?;
    Ok(self.hash == hash_read(file, self.length)?)
  }

  /// 先校验摘要，再把 `file` 中本段的 DwarFS 镜像解压到 `output_path`
  ///
  /// `path` 为 `file` 对应的文件路径，仅用于传递给解压器与拼装错误信息。
  /// 摘要不匹配时返回 `ErrorKind::InvalidData` 且不会解压。
  pub fn extract(&self, path: &Path, file: &mut File, output_path: &Path) -> Result<()> {
    if !self.hash(file)? {
      return Err(Error::new(ErrorKind::InvalidData, m!(DataVerifyFailed)));
    }
    dwarfs::extract(path, self.offset, self.length, output_path)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Cursor;
  use tempfile::NamedTempFile;
  use zerompk::to_msgpack_vec;

  /// 直接计算 xxh3 摘要，作为 hash_read 的期望值
  fn xxh3(data: &[u8]) -> u64 {
    let mut hasher = Xxh3Default::new();
    hasher.update(data);
    hasher.digest()
  }

  /// 每次最多返回 `chunk` 字节的读取器，用于验证 hash_read 的分块循环
  struct Chunked<'a> {
    data: &'a [u8],
    pos: usize,
    chunk: usize,
  }
  impl Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
      if self.pos >= self.data.len() {
        return Ok(0);
      }
      let n = min(self.chunk, min(buf.len(), self.data.len() - self.pos));
      buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
      self.pos += n;
      Ok(n)
    }
  }

  fn temp_with(data: &[u8]) -> NamedTempFile {
    use std::io::Write;
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(data).unwrap();
    file.flush().unwrap();
    file
  }

  #[test]
  fn payload_placeholder_is_16_bytes() {
    // 占位符会被链接器替换为 offset(u64) + length(u64)，因此必须正好 16 字节
    assert_eq!(PAYLOAD_PLACEHOLDER.len(), 16);
  }

  #[test]
  fn get_payload_rejects_unfilled_placeholder() {
    // 测试程序未经 post_build 回填，`.payload` 段仍是占位符，
    // 其字节被解析为一个远超文件长度的偏移，必须报错而不是读到垃圾数据
    let file = temp_with(b"win-appimg");
    let err = get_payload::<PayloadData>(&mut file.reopen().unwrap()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
  }

  #[test]
  fn show_length_bytes() {
    assert_eq!(show_length(0), "0 B");
    assert_eq!(show_length(1), "1 B");
    assert_eq!(show_length(512), "512 B");
    assert_eq!(show_length(1023), "1023 B");
    // 不足 1 KiB 时不使用小数
    assert!(!show_length(1023).contains('.'));
  }

  #[test]
  fn show_length_scales_units() {
    assert_eq!(show_length(1024), "1.00 KiB");
    assert_eq!(show_length(1024 * 1024), "1.00 MiB");
    assert_eq!(show_length(1024u64.pow(3)), "1.00 GiB");
    assert_eq!(show_length(1024u64.pow(4)), "1.00 TiB");
    assert_eq!(show_length(1024u64.pow(5)), "1.00 PiB");
    assert_eq!(show_length(1024u64.pow(6)), "1.00 EiB");
    assert_eq!(show_length(u64::MAX), "16.00 EiB");
  }

  #[test]
  fn show_length_fractional_values() {
    assert_eq!(show_length(1024 + 512), "1.50 KiB");
    assert_eq!(show_length(1024 * 1024 * 3 / 2), "1.50 MiB");
    // 边界：刚好小于下一级单位
    assert_eq!(show_length(1024 * 1024 - 1), "1024.00 KiB");
  }

  #[test]
  fn show_length_unit_boundaries() {
    // 恰好比下一级单位小 1 时仍使用当前单位
    assert_eq!(show_length(1024u64.pow(2) - 1), "1024.00 KiB");
    assert_eq!(show_length(1024u64.pow(3) - 1), "1024.00 MiB");
    assert_eq!(show_length(1024u64.pow(4) - 1), "1024.00 GiB");
  }

  #[test]
  fn show_length_is_monotonic() {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut last: Option<(usize, f64)> = None;
    for i in 0..64 {
      let text = show_length(1u64 << i);
      // 不应产生空串或 NaN
      assert!(!text.is_empty(), "1 << {i}");
      assert!(!text.contains("NaN"), "1 << {i} = {text}");

      let (value, unit) = text.split_once(' ').expect("数值与单位之间应有空格");
      let value: f64 = value.parse().expect("数值部分应可解析");
      let unit = UNITS.iter().position(|u| *u == unit).expect("单位应合法");
      // 输入递增时，单位不应降级；同一单位内数值必须递增
      if let Some((last_unit, last_value)) = last {
        assert!(unit >= last_unit, "1 << {i} = {text}");
        if unit == last_unit {
          assert!(value > last_value, "1 << {i} = {text}");
        }
      }
      last = Some((unit, value));
    }
  }

  #[test]
  fn copy_and_hash_chunked_preserves_bytes_and_input_boundary() {
    let input = b"abcdefghij";
    let mut reader = Chunked {
      data: input,
      pos: 0,
      chunk: 2,
    };
    let mut output = Vec::new();
    let digest = copy_and_hash(&mut reader, &mut output, 7).unwrap();
    // 按捕获的长度拷贝，即使文件增长也不能把追加内容写进载荷之后。
    assert_eq!(reader.pos, 7);
    assert_eq!(output, &input[..7]);
    assert_eq!(digest, xxh3(&input[..7]));
  }

  #[test]
  fn copy_and_hash_empty_length_does_not_consume_source() {
    let mut reader = Cursor::new(b"remaining bytes");
    let mut output = Vec::new();
    assert_eq!(
      copy_and_hash(&mut reader, &mut output, 0).unwrap(),
      xxh3(b"")
    );
    assert_eq!(reader.position(), 0);
    assert!(output.is_empty());
  }

  #[test]
  fn copy_and_hash_truncated_input_returns_unexpected_eof() {
    let mut output = Vec::new();
    let err = copy_and_hash(&b"abc"[..], &mut output, 4).unwrap_err();
    // 写入可能已开始，但调用者不会得到可用于发布载荷的摘要。
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
    assert_eq!(output, b"abc");
  }

  #[test]
  fn copy_and_hash_write_error_returns_failure() {
    struct RejectWrites;
    impl Write for RejectWrites {
      fn write(&mut self, _bytes: &[u8]) -> Result<usize> {
        Err(ErrorKind::PermissionDenied.into())
      }
      fn flush(&mut self) -> Result<()> {
        Ok(())
      }
    }
    let err = copy_and_hash(&b"abc"[..], RejectWrites, 3).unwrap_err();
    // 输出失败不应被误当成一次成功的复制。
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
  }

  #[test]
  fn hash_read_empty_length() {
    assert_eq!(hash_read(Cursor::new(Vec::new()), 0).unwrap(), xxh3(&[]));
    // 长度 0 时不读取任何数据，多余的输入被忽略
    assert_eq!(hash_read(Cursor::new(b"abc"), 0).unwrap(), xxh3(&[]));
  }

  #[test]
  fn hash_read_matches_xxh3() {
    let data = b"hello win-appimg";
    assert_eq!(
      hash_read(Cursor::new(data), data.len() as u64).unwrap(),
      xxh3(data)
    );
  }

  #[test]
  fn hash_read_only_reads_requested_length() {
    let data = b"abcdef";
    assert_eq!(hash_read(Cursor::new(data), 3).unwrap(), xxh3(b"abc"));
  }

  #[test]
  fn hash_read_is_independent_of_chunk_size() {
    // 数据大于默认缓冲，且每次只返回少量字节，用于覆盖多次循环
    let data: Vec<u8> = (0..(DEFAULT_BUF_SIZE as u64 * 2 + 1234))
      .map(|i| (i % 251) as u8)
      .collect();
    let expected = xxh3(&data);
    for chunk in [1, 7, 4096, DEFAULT_BUF_SIZE, data.len()] {
      let reader = Chunked {
        data: &data,
        pos: 0,
        chunk,
      };
      assert_eq!(
        hash_read(reader, data.len() as u64).unwrap(),
        expected,
        "chunk = {chunk}"
      );
    }
  }

  #[test]
  fn hash_read_different_data_differs() {
    assert_ne!(
      hash_read(Cursor::new(b"a"), 1).unwrap(),
      hash_read(Cursor::new(b"b"), 1).unwrap()
    );
    assert_ne!(
      hash_read(Cursor::new(b"ab"), 2).unwrap(),
      hash_read(Cursor::new(b"ba"), 2).unwrap()
    );
  }

  #[test]
  fn hash_read_unexpected_eof() {
    let err = hash_read(Cursor::new(b"abc"), 4).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
    // 读到 3 字节后遇到 EOF，仍缺 1 字节
    assert_eq!(
      err.to_string(),
      m!(HashError, show_length(4), show_length(1))
    );
  }

  #[test]
  fn hash_read_immediate_eof() {
    let err = hash_read(Cursor::new(Vec::new()), 1).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
  }

  #[test]
  fn hash_file_matches_content() {
    let file = temp_with(b"win-appimg payload");
    let mut file = file.reopen().unwrap();
    assert_eq!(hash_file(&mut file).unwrap(), xxh3(b"win-appimg payload"));
  }

  #[test]
  fn hash_file_empty_file() {
    let file = temp_with(b"");
    let mut file = file.reopen().unwrap();
    assert_eq!(hash_file(&mut file).unwrap(), xxh3(&[]));
  }

  #[test]
  fn hash_file_rewinds_before_hashing() {
    let file = temp_with(b"0123456789");
    let mut file = file.reopen().unwrap();
    // 先读取一部分，hash_file 应当先回到文件开头
    let mut buf = [0u8; 4];
    file.read_exact(&mut buf).unwrap();
    assert_eq!(hash_file(&mut file).unwrap(), xxh3(b"0123456789"));
  }

  #[test]
  fn payload_data_hash_matches() {
    let content = b"0123456789";
    let file = temp_with(content);
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 2,
      length: 5,
      hash: xxh3(b"23456"),
    };
    assert!(data.hash(&mut file).unwrap());
  }

  #[test]
  fn payload_data_hash_is_repeatable() {
    let file = temp_with(b"0123456789");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 2,
      length: 5,
      hash: xxh3(b"23456"),
    };
    // 每次校验都会重新定位到区间起点，连续调用结果应一致
    assert!(data.hash(&mut file).unwrap());
    assert!(data.hash(&mut file).unwrap());
  }

  #[test]
  fn payload_data_hash_mismatch() {
    let file = temp_with(b"0123456789");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 0,
      length: 10,
      hash: 0,
    };
    assert!(!data.hash(&mut file).unwrap());
  }

  #[test]
  fn payload_data_hash_zero_length_at_eof() {
    let file = temp_with(b"abc");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 3,
      length: 0,
      hash: xxh3(&[]),
    };
    // offset == 文件长度 且 length == 0 是合法边界
    assert!(data.hash(&mut file).unwrap());
  }

  #[test]
  fn payload_data_hash_rejects_offset_beyond_eof() {
    let file = temp_with(b"abc");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 4,
      length: 0,
      hash: 0,
    };
    let err = data.hash(&mut file).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(err.to_string(), m!(OffsetBeyondFile, 4, 3));
  }

  #[test]
  fn payload_data_hash_rejects_range_beyond_eof() {
    let file = temp_with(b"abc");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 2,
      length: 2,
      hash: 0,
    };
    let err = data.hash(&mut file).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
  }

  #[test]
  fn payload_data_extract_reads_image_at_offset() {
    use crate::dwarfs_enc::{CompressParam, Packer};
    use std::io::Write;

    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("hello.txt"), b"payload extract").unwrap();
    let image = NamedTempFile::new().unwrap();
    Packer::from(
      source.path(),
      image.reopen().unwrap(),
      CompressParam::Zstd(1),
    )
    .unwrap()
    .finish()
    .unwrap();
    let image_bytes = std::fs::read(image.path()).unwrap();

    // 模拟真实产物布局：镜像位于启动器之后的非零偏移处
    const PREFIX: &[u8] = b"launcher.exe placeholder";
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(PREFIX).unwrap();
    file.write_all(&image_bytes).unwrap();
    file.flush().unwrap();

    let data = PayloadData {
      offset: PREFIX.len() as u64,
      length: image_bytes.len() as u64,
      hash: xxh3(&image_bytes),
    };
    let mut opened = file.reopen().unwrap();
    assert!(data.hash(&mut opened).unwrap());

    let out = tempfile::tempdir().unwrap();
    let target = out.path().join("app");
    data.extract(file.path(), &mut opened, &target).unwrap();
    assert_eq!(
      std::fs::read_to_string(target.join("hello.txt")).unwrap(),
      "payload extract"
    );
  }

  #[test]
  fn payload_data_extract_rejects_mismatched_hash() {
    let file = temp_with(b"not a dwarfs image");
    let mut file = file.reopen().unwrap();
    let data = PayloadData {
      offset: 0,
      length: 18,
      hash: 0,
    };
    let err = data
      .extract(Path::new(""), &mut file, Path::new("out"))
      .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert_eq!(err.to_string(), m!(DataVerifyFailed));
  }

  #[test]
  fn payload_data_msgpack_roundtrip() {
    let data = PayloadData {
      offset: u64::MAX,
      length: 1234,
      hash: u64::MAX - 1,
    };
    let bytes = to_msgpack_vec(&data).unwrap();
    let decoded: PayloadData = from_msgpack(&bytes).unwrap();
    assert_eq!(decoded.offset, data.offset);
    assert_eq!(decoded.length, data.length);
    assert_eq!(decoded.hash, data.hash);
  }

  #[test]
  fn payload_msgpack_roundtrip() {
    let payload = Payload {
      depend: PayloadData {
        offset: 1,
        length: 2,
        hash: 3,
      },
      launcher: PayloadData {
        offset: 4,
        length: 5,
        hash: 6,
      },
    };
    let bytes = to_msgpack_vec(&payload).unwrap();
    let decoded: Payload = from_msgpack(&bytes).unwrap();
    assert_eq!(decoded.depend.offset, 1);
    assert_eq!(decoded.launcher.hash, 6);
  }

  #[test]
  fn launcher_payload_msgpack_roundtrip() {
    let payload = LauncherPayload {
      depend: PayloadData {
        offset: 1,
        length: 2,
        hash: 3,
      },
      image: PayloadData {
        offset: 4,
        length: 5,
        hash: 6,
      },
      exe_path: "app.exe".to_string(),
      exe_args: vec!["--flag".to_string(), "a b".to_string()],
      exe_workdir: Some("work".to_string()),
      exe_external: false,
      exe_started_time: 2,
      exe_console: true,
      exe_writable: WritableType::Memory,
      exe_single_instance: true,
    };
    let bytes = to_msgpack_vec(&payload).unwrap();
    assert_eq!(bytes[0], 0x9a, "启用单实例时应序列化为 10 元 fixarray");
    let decoded: LauncherPayload = from_msgpack(&bytes).unwrap();
    assert_eq!(decoded.exe_path, "app.exe");
    assert_eq!(
      decoded.exe_args,
      vec!["--flag".to_string(), "a b".to_string()]
    );
    assert_eq!(decoded.exe_workdir.as_deref(), Some("work"));
    assert!(!decoded.exe_external);
    assert!(decoded.exe_console);
    assert_eq!(decoded.exe_started_time, 2);
    assert_eq!(decoded.exe_writable, WritableType::Memory);
    assert!(decoded.exe_single_instance);
  }

  #[test]
  fn launcher_payload_optional_workdir_roundtrip() {
    let payload = LauncherPayload {
      depend: PayloadData {
        offset: 0,
        length: 0,
        hash: 0,
      },
      image: PayloadData {
        offset: 0,
        length: 0,
        hash: 0,
      },
      exe_path: String::new(),
      exe_args: Vec::new(),
      exe_workdir: None,
      exe_external: true,
      exe_started_time: 0,
      exe_console: false,
      exe_writable: WritableType::None,
      exe_single_instance: false,
    };
    let bytes = to_msgpack_vec(&payload).unwrap();
    assert_eq!(
      bytes[0], 0x99,
      "未启用单实例时应保持 9 元 fixarray 向后兼容旧载体"
    );
    let decoded: LauncherPayload = from_msgpack(&bytes).unwrap();
    assert!(decoded.exe_workdir.is_none());
    assert!(decoded.exe_args.is_empty());
    assert_eq!(decoded.exe_writable, WritableType::None);
    assert!(!decoded.exe_single_instance);
  }

  #[test]
  fn single_instance_mutex_names_normalize_paths_and_distinguish_apps() {
    let base = LauncherPayload {
      depend: PayloadData {
        offset: 0,
        length: 0,
        hash: 0,
      },
      image: PayloadData {
        offset: 1024,
        length: 4096,
        hash: 0x1234_5678_9abc_def0,
      },
      exe_path: r"bin\App.exe".to_string(),
      exe_args: vec!["--daemon".to_string()],
      exe_workdir: None,
      exe_external: false,
      exe_started_time: 0,
      exe_console: false,
      exe_writable: WritableType::None,
      exe_single_instance: true,
    };

    // 同一路径的不同写法（扩展路径前缀、斜杠方向、盘符大小写）必须生成完全一致的互斥体名
    let m1 = base.single_instance_mutex_names(r"\\?\C:\Program Files\Demo\MyApp.exe");
    let m2 = base.single_instance_mutex_names("c:/program files/demo/myapp.exe");
    assert_eq!(m1, m2);
    assert_eq!(m1.len(), 2);
    assert!(m1.iter().all(|n| n.starts_with(r"Local\WinAppImg.")));

    // UNC 扩展路径前缀 \\?\UNC\Server\Share\... 与 \\Server\Share\... 也必须归一
    let unc1 = base.single_instance_mutex_names(r"\\?\UNC\Filesrv\Tools\MyApp.exe");
    let unc2 = base.single_instance_mutex_names(r"\\filesrv\tools\myapp.exe");
    assert_eq!(unc1, unc2);

    // 同一打包产物复制到另一目录时，Image 互斥体依然相同，从而阻止副本同时启动
    let copy_names = base.single_instance_mutex_names(r"D:\Downloads\MyApp (1).exe");
    let img_m1 = m1.iter().find(|n| n.contains(".Image.")).unwrap();
    let img_copy = copy_names.iter().find(|n| n.contains(".Image.")).unwrap();
    assert_eq!(img_m1, img_copy);

    // 不同应用镜像或不同外部命令参数应产生互不冲突的 Image 互斥体
    let mut other_app = base.clone();
    other_app.exe_args = vec!["--other".to_string()];
    let other_names = other_app.single_instance_mutex_names(r"D:\Other\OtherApp.exe");
    assert!(other_names.iter().all(|n| !m1.contains(n)));
  }

  #[test]
  fn writable_type_roundtrip() {
    for i in [
      WritableType::None,
      WritableType::Save,
      WritableType::Temp,
      WritableType::Memory,
    ] {
      let bytes = to_msgpack_vec(&i).unwrap();
      assert_eq!(from_msgpack::<WritableType>(&bytes).unwrap(), i);
    }
  }

  #[test]
  fn msgpack_rejects_truncated_data() {
    let bytes = to_msgpack_vec(&PayloadData {
      offset: 1,
      length: 2,
      hash: 3,
    })
    .unwrap();
    assert!(from_msgpack::<PayloadData>(&bytes[..bytes.len() - 1]).is_err());
  }
}
