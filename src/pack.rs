use std::{
  collections::HashSet,
  env,
  ffi::OsStr,
  fs::{self, File},
  io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write, copy},
  path::{Path, PathBuf},
  process::{Command, Stdio},
};

use dwarfs::{Archive, AsChunks, InodeKind, archive::IsInode};
use editpe::{
  Image, ResourceDirectory, ResourceEntryName, VersionStringTable,
  constants::{RT_GROUP_ICON, RT_ICON, RT_VERSION},
  types::VersionU32,
};
use zerompk::{from_msgpack, to_msgpack_vec};

use crate::{
  PathConvert,
  dwarfs::SegmentFile,
  dwarfs_enc::{self, EntryProgress},
  include_lang,
  payload::{
    LauncherPayload, Payload, PayloadData, WritableType, copy_and_hash, find_pe_offset,
    get_payload, hash_file, show_length,
  },
};

include_lang!();

/// PE 子系统 `IMAGE_SUBSYSTEM_WINDOWS_GUI`（图形界面程序，无默认控制台）
pub const SUBSYSTEM_WINDOWS_GUI: u16 = 2;

/// PE 子系统 `IMAGE_SUBSYSTEM_WINDOWS_CUI`（带控制台窗口的字符界面程序）
///
/// 启动程序默认编译为 GUI（`2`），启用 `--show-console` 时改写为该值。
pub const SUBSYSTEM_WINDOWS_CUI: u16 = 3;

/// 内置打包器（ZSTD）默认压缩等级，与 CLI 默认 `-c` 值保持一致
pub const DEFAULT_COMPRESS_LEVEL: i32 = 22;

/// 内置打包器（ZSTD）支持的最小压缩等级
pub const MIN_COMPRESS_LEVEL: i32 = 1;

/// 内置打包器（ZSTD）支持的最大压缩等级
pub const MAX_COMPRESS_LEVEL: i32 = 22;

/// 调用外部 `mkdwarfs` 时的默认压缩等级（`mkdwarfs` 官方默认推荐等级 `7`）
pub const MKDWARFS_DEFAULT_COMPRESS_LEVEL: i32 = 7;

/// 外部 `mkdwarfs` 支持的最小压缩等级
pub const MKDWARFS_MIN_COMPRESS_LEVEL: i32 = 1;

/// 外部 `mkdwarfs` 支持的最大压缩等级
pub const MKDWARFS_MAX_COMPRESS_LEVEL: i32 = 9;

/// 外部 `mkdwarfs` 切换为 LZMA 压缩的起始等级（`8` 和 `9` 会导致无法使用兼容模式）
pub const MKDWARFS_LZMA_WARN_LEVEL: i32 = 8;

/// 返回指定打包后端对应的默认压缩等级（内置 ZSTD 为 `22`，外部 `mkdwarfs` 为 `7`）
pub const fn default_compress_level(use_mkdwarfs: bool) -> i32 {
  if use_mkdwarfs {
    MKDWARFS_DEFAULT_COMPRESS_LEVEL
  } else {
    DEFAULT_COMPRESS_LEVEL
  }
}

/// 返回指定打包后端支持的压缩等级闭区间 `(min, max)`（内置 ZSTD 为 `(1, 22)`，外部 `mkdwarfs` 为 `(1, 9)`）
pub const fn compress_level_bounds(use_mkdwarfs: bool) -> (i32, i32) {
  if use_mkdwarfs {
    (MKDWARFS_MIN_COMPRESS_LEVEL, MKDWARFS_MAX_COMPRESS_LEVEL)
  } else {
    (MIN_COMPRESS_LEVEL, MAX_COMPRESS_LEVEL)
  }
}

/// 解析并校验最终生效的压缩等级
///
/// `level` 为 `None` 时按 `use_mkdwarfs` 返回对应默认值（内置 ZSTD 为 `22`，外部 `mkdwarfs` 为 `7`）；
/// 超出对应有效区间（`1..=22` 或 `1..=9`）时返回 `ErrorKind::InvalidInput`。
pub fn resolve_compress_level(level: Option<i32>, use_mkdwarfs: bool) -> Result<i32> {
  let resolved = level.unwrap_or_else(|| default_compress_level(use_mkdwarfs));
  let (min_level, max_level) = compress_level_bounds(use_mkdwarfs);
  if !(min_level..=max_level).contains(&resolved) {
    return Err(Error::new(
      ErrorKind::InvalidInput,
      m!(InvalidCompressLevel, resolved, min_level, max_level),
    ));
  }
  Ok(resolved)
}

/// 扫描源目录或镜像时最多收集的候选可执行文件数量，避免巨型目录占用过多内存
const MAX_CANDIDATE_EXECUTABLES: usize = 64;

/// 打包配置项，与 `win-appimg-cli` 的全部命令行参数一一对齐
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackOptions {
  /// 源路径：目录会递归构建 DwarFS 镜像；文件则直接作为已有 DwarFS 镜像复用
  pub source: PathBuf,
  /// 输出 `.exe` 文件路径，扩展名非 `.exe` 时自动补齐
  pub output: PathBuf,
  /// `--` 之后的启动程序与固定启动参数，参数中的 `{}` 会在运行时替换为应用根目录
  pub command: Vec<String>,
  /// 应用工作目录（`-w, --workdir`），相对路径相对镜像挂载点解析
  pub workdir: Option<PathBuf>,
  /// 压缩等级（`-c, --compress-level`：内置 ZSTD 为 `1..=22` 默认 `22`；`--use-mkdwarfs` 为 `1..=9` 默认 `7`）
  pub compress_level: i32,
  /// 是否启动外部系统程序（`-e, --external`）
  pub external: bool,
  /// 是否省略内嵌运行时依赖包（`--no-depend`）
  pub no_depend: bool,
  /// 是否显示控制台窗口（`--show-console`）
  pub show_console: bool,
  /// 是否在清单中请求管理员权限（`--req-admin`）
  pub req_admin: bool,
  /// 是否启用单实例运行检测，阻止重复启动（`--single-instance`）
  pub single_instance: bool,
  /// 是否从启动程序复制版本信息资源（`--copy-info`）
  pub copy_info: bool,
  /// 是否从启动程序复制图标资源（`--copy-icon`）
  pub copy_icon: bool,
  /// 自定义版本信息键值对列表（`--set-info KEY=VALUE`）
  pub set_info: Vec<(String, String)>,
  /// 自定义 `.ico` 图标文件路径（`--set-icon`）
  pub set_icon: Option<PathBuf>,
  /// 自定义 UAC 清单文件路径（`--set-manifest`）
  pub set_manifest: Option<PathBuf>,
  /// 是否调用外部 `mkdwarfs` 构建镜像（`--use-mkdwarfs`）
  pub use_mkdwarfs: bool,
  /// 启动后在该秒数内退出视为启动失败（`--started-time`，`0` 表示不检查）
  pub started_time: u16,
  /// 可写层存储模式（默认只读 / `--write` / `--write-temp` / `--write-memory`）
  pub writable: WritableType,
}

impl Default for PackOptions {
  fn default() -> Self {
    Self {
      source: PathBuf::new(),
      output: PathBuf::new(),
      command: Vec::new(),
      workdir: None,
      compress_level: DEFAULT_COMPRESS_LEVEL,
      external: false,
      no_depend: false,
      show_console: false,
      req_admin: false,
      single_instance: false,
      copy_info: false,
      copy_icon: false,
      set_info: Vec::new(),
      set_icon: None,
      set_manifest: None,
      use_mkdwarfs: false,
      started_time: 0,
      writable: WritableType::None,
    }
  }
}

/// 启动器与运行时依赖包的载体来源
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PayloadCarrier {
  /// 从当前正在运行的可执行文件 `.payload` 段读取（`post_build` 处理后的标准发布形态）
  CurrentExe,
  /// 从外部独立的 `launcher.exe` 与可选的 `depend.dwarfs` 文件读取（适用于本地开发调试或跨平台独立打包）
  Standalone {
    /// Windows 启动器 PE 文件路径（`launcher.exe`）
    launcher: PathBuf,
    /// 可选的运行时依赖 DwarFS 镜像路径（`depend.dwarfs`），启用 `no_depend` 时可为 `None`
    depend: Option<PathBuf>,
  },
}

/// 自动探测到的默认载体状态，供 GUI 在启动时展示环境就绪度
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetectedCarrier {
  /// 当前可执行文件自身已由 `post_build` 内嵌完整载体
  EmbeddedInSelf(Payload),
  /// 当前可执行文件未内嵌载体，但在同级构建目录探测到外部独立文件
  StandaloneFiles {
    /// 探测到的 `launcher.exe` 路径
    launcher: PathBuf,
    /// 探测到的 `depend.dwarfs` 路径（若存在）
    depend: Option<PathBuf>,
  },
  /// 未探测到任何可用载体，需要运行 `post_build` 或手动指定 `launcher.exe`
  Missing,
}

/// 打包过程中的阶段枚举，用于驱动 GUI 阶段指示器与进度条
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackStage {
  /// 校验参数并准备源镜像（递归打包目录或打开已有 `.dwarfs`）
  BuildImage,
  /// 解析并改写启动器 PE 头与资源目录（子系统、UAC 清单、版本信息、图标）
  RewriteLauncherPe,
  /// 写出运行时依赖包（`depend.dwarfs`）
  WriteDependencies,
  /// 写出应用 DwarFS 镜像并计算 XXH3 校验和
  WriteAppImage,
  /// 序列化 `LauncherPayload` 并回填 PE `.payload` 段偏移
  FinalizePayload,
  /// 全部流程处理完成
  Complete,
}

/// 日志消息级别，对应 CLI 的三类前缀符号
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackLogKind {
  /// 顶层阶段日志（CLI 前缀 `=>`）
  Stage,
  /// 子步骤详情日志（CLI 前缀 `-->`）
  Step,
  /// 非阻塞告警日志（CLI 前缀 `!->`）
  Warning,
}

impl PackLogKind {
  /// 返回与 `win-appimg-cli` 完全一致的控制台前缀字符串
  pub const fn cli_prefix(self) -> &'static str {
    match self {
      Self::Stage => "=>",
      Self::Step => "-->",
      Self::Warning => "!->",
    }
  }
}

/// 打包过程向调用方推送的实时事件
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackEvent {
  /// 进入新的打包阶段
  Stage(PackStage),
  /// 与 CLI 输出一一对应的格式化日志行
  Log {
    /// 日志级别与前缀类型
    kind: PackLogKind,
    /// 不含前缀箭头的日志正文
    message: String,
  },
  /// 目录打包时的单条目实时进度
  Entry {
    /// 已打包文件数
    files_done: u64,
    /// 已打包目录数
    dirs_done: u64,
    /// 已读取的源文件总字节数
    bytes_done: u64,
    /// 当前处理到的镜像内相对路径
    target: String,
  },
}

/// 打包成功后的结果摘要
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackReport {
  /// 最终生成的 `.exe` 文件路径（已自动补齐 `.exe` 后缀）
  pub output_path: PathBuf,
  /// 最终生成的 `.exe` 文件总字节数
  pub output_length: u64,
  /// 改写资源后的启动器段字节数
  pub launcher_length: u64,
  /// 写入的依赖段字节数（启用 `no_depend` 时为 `0`）
  pub depend_length: u64,
  /// 写入的应用 DwarFS 镜像段字节数
  pub image_length: u64,
  /// 写入文件末尾的 `LauncherPayload` 结构快照
  pub launcher_payload: LauncherPayload,
}

/// 源路径的类型识别结果
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
  /// 普通文件系统目录，打包时将递归构建 DwarFS 镜像
  Directory,
  /// 预构建的 DwarFS 镜像文件，打包时将直接复用
  DwarfsArchive,
  /// 非 DwarFS 的普通文件（直接复用但可能无法挂载，供界面提示风险）
  RawFile,
}

/// 源目录或源镜像的静态扫描摘要，供 GUI 展示体积统计与一键选择启动程序
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceSummary {
  /// 源路径类型
  pub kind: SourceKind,
  /// 普通文件总数
  pub file_count: u64,
  /// 子目录总数
  pub dir_count: u64,
  /// 符号链接总数
  pub symlink_count: u64,
  /// 源文件原始逻辑总字节数
  pub logical_bytes: u64,
  /// 若源本身是文件，记录其磁盘压缩后字节数；目录则为 `None`
  pub archive_bytes: Option<u64>,
  /// 自动发现的候选启动程序相对路径列表（按路径排序，最多 64 项）
  pub candidate_executables: Vec<String>,
}

/// 内嵌数据段的摘要校验状态
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentCheck {
  /// 段在文件中的起始偏移
  pub offset: u64,
  /// 段字节长度
  pub length: u64,
  /// 记录的预期 XXH3 摘要
  pub expected_hash: u64,
  /// 实际字节计算的 XXH3 摘要是否与预期一致
  pub hash_valid: bool,
}

/// 已打包 WinAppImg `.exe` 产物的详细解析信息
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackagedExeInspection {
  /// PE 子系统值（`2` = GUI，`3` = CUI）
  pub subsystem: u16,
  /// 清单是否请求管理员权限（包含 `requireAdministrator`）
  pub requires_admin: bool,
  /// PE 资源表中的版本信息键值对（按字典序排列）
  pub version_strings: Vec<(String, String)>,
  /// 内嵌依赖段校验信息（未内嵌依赖时 `length == 0`）
  pub depend_check: SegmentCheck,
  /// 内嵌应用镜像段校验信息
  pub image_check: SegmentCheck,
  /// 反序列化出的启动配置
  pub launcher_payload: LauncherPayload,
  /// 内嵌应用 DwarFS 镜像的文件树统计（镜像损坏时为 `None`）
  pub image_summary: Option<SourceSummary>,
}

/// 产物或镜像逆向检查结果
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactInspection {
  /// 完整的已打包 WinAppImg `.exe` 可执行镜像
  PackagedExe {
    /// 文件总字节数
    file_size: u64,
    /// 详细结构与校验报告
    detail: Box<PackagedExeInspection>,
  },
  /// 独立的 `.dwarfs` 文件系统镜像
  StandaloneDwarfs {
    /// 镜像文件字节数
    file_size: u64,
    /// 镜像内部文件树与逻辑大小摘要
    summary: SourceSummary,
  },
}

/// 生成等效 CLI 命令时所使用的目标 Shell 语法
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CliShell {
  /// POSIX Bash / Zsh（单引号与反斜杠转义）
  #[default]
  Bash,
  /// Windows PowerShell（单引号双写转义）
  PowerShell,
  /// Windows CMD（双引号包裹）
  Cmd,
}

/// 构造带国际化文案的用户取消打包错误（`ErrorKind::Interrupted`）
pub fn cancelled_error() -> Error {
  Error::new(ErrorKind::Interrupted, m!(PackCancelled))
}

/// 确保输出路径以 `.exe` 结尾（不区分大小写）
///
/// 没有扩展名或扩展名不是 `exe` 时追加 `.exe`，其余情况原样返回。
pub fn ensure_exe_extension(path: PathBuf) -> PathBuf {
  if let Some(ext) = path.extension()
    && ext.eq_ignore_ascii_case("exe")
  {
    return path;
  }
  let mut name = path.file_name().unwrap_or(OsStr::new("")).to_os_string();
  name.push(".exe");
  let mut path = path;
  path.set_file_name(name);
  path
}

/// 把 `a.b.c.d` 形式的字符串写入 PE 二进制版本字段
///
/// 每段按 `u16` 解析，非法或溢出段按 `0` 处理，最多使用前 4 段。
pub fn set_version(string: &str, version: &mut VersionU32) {
  let parts = parse_version_segments(string);
  version.major = (parts[0] as u32) << 16 | parts[1] as u32;
  version.minor = (parts[2] as u32) << 16 | parts[3] as u32;
}

/// 解析 `a.b.c.d` 版本号字符串并返回规范化后的四段 `u16` 数组
///
/// 与 [`set_version`] 共用完全一致的解析规则，便于 GUI 实时预览写入 PE 头的二进制版本号。
pub fn parse_version_segments(string: &str) -> [u16; 4] {
  let mut v = [0u16; 4];
  for (n, segment) in string.split('.').take(4).enumerate() {
    v[n] = segment.parse().unwrap_or(0);
  }
  v
}

/// 解析单条 `KEY=VALUE` 形式的版本信息字符串
///
/// 不包含 `=` 或键名为空时返回 `ErrorKind::InvalidInput`。
pub fn parse_info_pair(raw: &str) -> Result<(String, String)> {
  let (key, value) = raw
    .split_once('=')
    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, m!(InvalidInputInfo, raw)))?;
  if key.is_empty() {
    return Err(Error::new(
      ErrorKind::InvalidInput,
      m!(InvalidInputInfo, raw),
    ));
  }
  Ok((key.to_string(), value.to_string()))
}

/// 自动探测当前运行环境下可用的启动器与依赖载体
///
/// 优先读取当前可执行文件内嵌的 [`Payload`]；若尚未执行 `post_build`，
/// 则依次在可执行文件同目录、父级构建目录与当前工作目录的 `target/` 下查找 `launcher.exe` 与 `depend.dwarfs`。
pub fn detect_default_carrier() -> DetectedCarrier {
  if let Ok(exe) = env::current_exe() {
    if let Ok(mut file) = File::open(&exe)
      && let Ok(payload) = get_payload::<Payload>(&mut file)
    {
      return DetectedCarrier::EmbeddedInSelf(payload);
    }

    if let Some(exe_dir) = exe.parent()
      && let Some(found) = probe_standalone_carrier_dir(exe_dir)
    {
      return found;
    }
  }

  if let Ok(cwd) = env::current_dir() {
    for candidate in [
      cwd.join("target").join("release"),
      cwd.join("target").join("debug"),
      cwd.clone(),
    ] {
      if let Some(found) = probe_standalone_carrier_dir(&candidate) {
        return found;
      }
    }
  }

  DetectedCarrier::Missing
}

/// 在指定构建目录下查找独立的 `launcher.exe` 与可选的 `depend.dwarfs`
fn probe_standalone_carrier_dir(dir: &Path) -> Option<DetectedCarrier> {
  let launcher = dir.join("launcher.exe");
  if !launcher.is_file() {
    return None;
  }
  let depend = [
    dir.join("depend.dwarfs"),
    dir
      .parent()
      .map(|p| p.join("depend.dwarfs"))
      .unwrap_or_default(),
  ]
  .into_iter()
  .find(|p| !p.as_os_str().is_empty() && p.is_file());

  Some(DetectedCarrier::StandaloneFiles { launcher, depend })
}

/// 检测系统环境变量 `PATH` 中是否能找到外部 `mkdwarfs` 可执行文件
pub fn has_mkdwarfs_in_path() -> bool {
  let Some(path_var) = env::var_os("PATH") else {
    return false;
  };
  for dir in env::split_paths(&path_var) {
    if is_mkdwarfs_in_dir(&dir) {
      return true;
    }
  }
  false
}

#[cfg(unix)]
fn is_mkdwarfs_in_dir(dir: &Path) -> bool {
  use std::os::unix::fs::PermissionsExt;
  let candidate = dir.join("mkdwarfs");
  candidate
    .metadata()
    .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    .unwrap_or(false)
}

#[cfg(windows)]
fn is_mkdwarfs_in_dir(dir: &Path) -> bool {
  dir.join("mkdwarfs.exe").is_file() || dir.join("mkdwarfs.cmd").is_file()
}

#[cfg(not(any(unix, windows)))]
fn is_mkdwarfs_in_dir(dir: &Path) -> bool {
  dir.join("mkdwarfs").is_file()
}

/// 使用当前可执行文件内嵌的载体把源目录或源镜像打包为单文件 `.exe`
///
/// 行为与 `win-appimg-cli` 完全一致。
/// 参数非法返回 `ErrorKind::InvalidInput`，源或启动命令缺失返回 `ErrorKind::NotFound`，
/// PE / DwarFS 数据异常返回 `ErrorKind::InvalidData`，回调取消返回 `ErrorKind::Interrupted`。
pub fn pack<F>(options: &PackOptions, mut on_event: F) -> Result<PackReport>
where
  F: FnMut(PackEvent) -> Result<()>,
{
  pack_with_carrier(options, &PayloadCarrier::CurrentExe, &mut on_event)
}

/// 使用指定的 [`PayloadCarrier`] 执行完整打包流水线，并通过 `on_event` 推送实时日志与进度
///
/// - 压缩等级超出当前打包器支持区间（内置 ZSTD 为 `1..=22`，`--use-mkdwarfs` 为 `1..=9`）、启动命令为空、输出路径为空或 `set_info` 键名为空时返回 `ErrorKind::InvalidInput`
/// - 源路径、启动程序、图标或清单文件不存在时返回 `ErrorKind::NotFound`
/// - `on_event` 返回错误（例如 `ErrorKind::Interrupted`）时立即终止，并自动清理尚未写完的输出文件
pub fn pack_with_carrier<F>(
  options: &PackOptions,
  carrier: &PayloadCarrier,
  on_event: &mut F,
) -> Result<PackReport>
where
  F: FnMut(PackEvent) -> Result<()>,
{
  resolve_compress_level(Some(options.compress_level), options.use_mkdwarfs)?;
  if options.output.as_os_str().is_empty() {
    return Err(Error::new(ErrorKind::InvalidInput, m!(EmptyOutputPath)));
  }

  let (mut exe_path, exe_args) = if let Some((p, a)) = options.command.split_first() {
    if p.is_empty() {
      return Err(Error::new(ErrorKind::InvalidInput, m!(InputCommand)));
    }
    (PathBuf::from(p), a.to_vec())
  } else {
    return Err(Error::new(ErrorKind::InvalidInput, m!(InputCommand)));
  };

  for (key, _) in &options.set_info {
    if key.is_empty() || key.contains('=') {
      return Err(Error::new(
        ErrorKind::InvalidInput,
        m!(InvalidInputInfo, key),
      ));
    }
  }

  on_event(PackEvent::Stage(PackStage::BuildImage))?;
  let mut exe_real_path = None;

  let mut source_file = if options.source.is_dir() {
    if !options.external {
      if !exe_path.is_absolute() && options.source.join(&exe_path).exists() {
        exe_real_path = Some(options.source.join(&exe_path));
      } else if let Ok(p) = exe_path.to_relative_limit(&options.source) {
        exe_real_path = Some(exe_path);
        exe_path = p;
      } else if exe_path.exists() {
        exe_real_path = Some(exe_path.clone());
        exe_path = exe_path.to_absolute()?;
      } else {
        return Err(Error::new(ErrorKind::NotFound, m!(NotFoundCommand)));
      }
    }

    emit_log(
      on_event,
      PackLogKind::Stage,
      format!("{}: {}", m!(BuildImage), options.source.display()),
    )?;
    let temp_file = tempfile::tempfile()?;
    if options.use_mkdwarfs {
      if options.compress_level >= MKDWARFS_LZMA_WARN_LEVEL {
        emit_log(
          on_event,
          PackLogKind::Warning,
          m!(MkdwarfsLzmaWarning, options.compress_level),
        )?;
      }
      if !Command::new("mkdwarfs")
        .arg("-l")
        .arg(options.compress_level.to_string())
        .arg("-i")
        .arg(options.source.as_os_str())
        .arg("-o")
        .arg("-")
        .stdout(Stdio::from(temp_file.try_clone()?))
        .status()?
        .success()
      {
        return Err(Error::new(ErrorKind::InvalidData, m!(BuildImageFail)));
      }
    } else {
      let mut progress_cb = |entry: &EntryProgress<'_>| -> Result<()> {
        on_event(PackEvent::Entry {
          files_done: entry.files_done,
          dirs_done: entry.dirs_done,
          bytes_done: entry.bytes_done,
          target: entry.target.to_string_lossy().to_string(),
        })
      };
      dwarfs_enc::Packer::from_with_progress(
        &options.source,
        &temp_file,
        dwarfs_enc::CompressParam::Zstd(options.compress_level),
        &mut progress_cb,
      )?
      .finish()?;
    }
    temp_file
  } else if options.source.is_file() {
    File::open(&options.source)?
  } else {
    return Err(Error::new(ErrorKind::NotFound, m!(NotFoundSource)));
  };

  if exe_path.is_absolute() {
    emit_log(
      on_event,
      PackLogKind::Warning,
      format!("{} {}", m!(AbsoluteCommand), exe_path.display()),
    )?;
  }
  if let Some(p) = &options.workdir
    && p.is_absolute()
  {
    emit_log(
      on_event,
      PackLogKind::Warning,
      format!("{} {}", m!(AbsoluteWorkdir), p.display()),
    )?;
  }

  let resolved_carrier = open_carrier(carrier, options.no_depend)?;
  let output_path = ensure_exe_extension(options.output.clone());

  emit_log(
    on_event,
    PackLogKind::Stage,
    format!("{}: {}", m!(BuildFile), output_path.display()),
  )?;
  if let Some(parent) = output_path.parent()
    && !parent.as_os_str().is_empty()
  {
    fs::create_dir_all(parent)?;
  }
  let mut output_file = File::create(&output_path)?;

  let write_result = assemble_output_exe(
    options,
    exe_path,
    exe_args,
    exe_real_path,
    &mut source_file,
    resolved_carrier,
    &output_path,
    &mut output_file,
    on_event,
  );

  // 一旦输出文件创建后中途出错或被用户取消，主动清理残缺文件，避免留下损坏的 .exe
  if write_result.is_err() {
    drop(output_file);
    let _ = fs::remove_file(&output_path);
  }
  write_result
}

/// 已打开的载体句柄与各段元数据
struct OpenedCarrier {
  launcher_file: File,
  launcher_offset: u64,
  launcher_length: u64,
  depend: Option<(File, PayloadData)>,
}

/// 打开并校验载体中的启动器与可选依赖包
fn open_carrier(carrier: &PayloadCarrier, no_depend: bool) -> Result<OpenedCarrier> {
  match carrier {
    PayloadCarrier::CurrentExe => {
      let mut file = File::open(env::current_exe()?)?;
      let payload = get_payload::<Payload>(&mut file)?;
      let depend_handle = if no_depend {
        None
      } else {
        Some((file.try_clone()?, payload.depend))
      };
      Ok(OpenedCarrier {
        launcher_file: file,
        launcher_offset: payload.launcher.offset,
        launcher_length: payload.launcher.length,
        depend: depend_handle,
      })
    }
    PayloadCarrier::Standalone { launcher, depend } => {
      let launcher_file = File::open(launcher)?;
      let launcher_length = launcher_file.metadata()?.len();
      let depend_handle = if no_depend {
        None
      } else {
        let depend_path = depend
          .as_ref()
          .ok_or_else(|| Error::new(ErrorKind::NotFound, m!(MissingDependCarrier)))?;
        let mut depend_file = File::open(depend_path)?;
        let depend_length = depend_file.metadata()?.len();
        let depend_hash = hash_file(&mut depend_file)?;
        Some((
          depend_file,
          PayloadData {
            offset: 0,
            length: depend_length,
            hash: depend_hash,
          },
        ))
      };
      Ok(OpenedCarrier {
        launcher_file,
        launcher_offset: 0,
        launcher_length,
        depend: depend_handle,
      })
    }
  }
}

/// 将启动器 PE、依赖段、应用镜像段与 `LauncherPayload` 组装写入 `output_file`
#[allow(clippy::too_many_arguments)]
// 内部流水线步骤直接承接上层已解析并打开的文件句柄，保持单次线性写入而无需额外包装临时结构体
fn assemble_output_exe<F>(
  options: &PackOptions,
  exe_path: PathBuf,
  exe_args: Vec<String>,
  exe_real_path: Option<PathBuf>,
  source_file: &mut File,
  mut carrier: OpenedCarrier,
  output_path: &Path,
  output_file: &mut File,
  on_event: &mut F,
) -> Result<PackReport>
where
  F: FnMut(PackEvent) -> Result<()>,
{
  on_event(PackEvent::Stage(PackStage::RewriteLauncherPe))?;
  emit_log(
    on_event,
    PackLogKind::Step,
    format!(
      "{} {}",
      m!(ReadProgram),
      show_length(carrier.launcher_length)
    ),
  )?;
  carrier
    .launcher_file
    .seek(SeekFrom::Start(carrier.launcher_offset))?;
  let mut launcher_reader = carrier.launcher_file.take(carrier.launcher_length);
  let mut image = Image::parse_reader(&mut launcher_reader)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadProgramError, e)))?;

  if options.show_console {
    emit_log(
      on_event,
      PackLogKind::Step,
      format!("{}: {SUBSYSTEM_WINDOWS_CUI}", m!(WriteSubsystem)),
    )?;
    image.set_subsystem(SUBSYSTEM_WINDOWS_CUI);
  }

  let mut image_resource: Option<ResourceDirectory> = None;

  if options.req_admin {
    emit_log(on_event, PackLogKind::Step, m!(WriteReqAdmin).to_string())?;
    let mut resource =
      image_resource.unwrap_or_else(|| image.resource_directory().cloned().unwrap_or_default());

    let manifest = resource
      .get_manifest()
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadManifestError, e)))?
      .ok_or_else(|| Error::new(ErrorKind::NotFound, m!(NotFoundManifest)))?
      .replace("asInvoker", "requireAdministrator");

    resource
      .set_manifest(&manifest)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteManifestError, e)))?;
    image_resource = Some(resource);
  }

  if options.copy_info || options.copy_icon {
    let path = exe_real_path.ok_or_else(|| Error::new(ErrorKind::NotFound, m!(NotFoundCommand)))?;
    let exe_resource = Image::parse_file(&path)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadCommandError, e)))?
      .resource_directory()
      .cloned()
      .ok_or_else(|| Error::new(ErrorKind::InvalidData, m!(ReadCommandResourceError)))?;

    let mut resource =
      image_resource.unwrap_or_else(|| image.resource_directory().cloned().unwrap_or_default());
    let mut copy_entry = |id: u32| {
      let name = &ResourceEntryName::ID(id);
      resource.root_mut().insert(
        name,
        exe_resource
          .root()
          .get(name)
          .ok_or_else(|| Error::new(ErrorKind::NotFound, m!(ReadCommandError, name)))?
          .clone(),
      );
      Ok::<(), Error>(())
    };

    if options.copy_info {
      emit_log(on_event, PackLogKind::Step, m!(CopyInfo).to_string())?;
      copy_entry(RT_VERSION as u32)?;
    }

    if options.copy_icon {
      emit_log(on_event, PackLogKind::Step, m!(CopyIcon).to_string())?;
      copy_entry(RT_ICON as u32)?;
      copy_entry(RT_GROUP_ICON as u32)?;
    }
    image_resource = Some(resource);
  }

  if !options.set_info.is_empty() {
    let raw_pairs: Vec<String> = options
      .set_info
      .iter()
      .map(|(k, v)| format!("{k}={v}"))
      .collect();
    emit_log(
      on_event,
      PackLogKind::Step,
      format!("{}: {raw_pairs:?}", m!(WriteInfo)),
    )?;
    let mut resource =
      image_resource.unwrap_or_else(|| image.resource_directory().cloned().unwrap_or_default());

    let mut version_info = resource
      .get_version_info()
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(ReadInfoError, e)))?
      .unwrap_or_default();
    if version_info.strings.is_empty() {
      version_info.strings.push(VersionStringTable {
        key: "040904b0".to_string(),
        ..VersionStringTable::default()
      });
    }

    for (key, value) in &options.set_info {
      version_info.strings[0]
        .strings
        .insert(key.clone(), value.clone());
      match key.as_str() {
        "FileVersion" => set_version(value, &mut version_info.info.file_version),
        "ProductVersion" => set_version(value, &mut version_info.info.product_version),
        _ => {}
      }
    }

    resource
      .set_version_info(&version_info)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteInfoError, e)))?;
    image_resource = Some(resource);
  }

  if let Some(icon) = &options.set_icon {
    let icon_str = icon.to_string_lossy();
    emit_log(
      on_event,
      PackLogKind::Step,
      format!("{}: {icon_str}", m!(WriteIcon)),
    )?;
    let mut resource =
      image_resource.unwrap_or_else(|| image.resource_directory().cloned().unwrap_or_default());
    resource
      .set_main_icon_file(&icon_str)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteIconError, e)))?;
    image_resource = Some(resource);
  }

  if let Some(manifest) = &options.set_manifest {
    emit_log(
      on_event,
      PackLogKind::Step,
      format!("{}: {}", m!(WriteManifest), manifest.display()),
    )?;
    let manifest_xml = fs::read_to_string(manifest)?;
    let mut resource =
      image_resource.unwrap_or_else(|| image.resource_directory().cloned().unwrap_or_default());
    resource
      .set_manifest(&manifest_xml)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteManifestError, e)))?;
    image_resource = Some(resource);
  }

  if let Some(resource) = image_resource {
    emit_log(on_event, PackLogKind::Step, m!(WriteResource).to_string())?;
    image
      .set_resource_directory(resource)
      .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteResourceError, e)))?;
  }

  let launcher_payload_offset = find_pe_offset(&image)?;
  image
    .write_writer(&mut *output_file)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(WriteProgramError, e)))?;
  let launcher_length = output_file.metadata()?.len();
  emit_log(
    on_event,
    PackLogKind::Step,
    format!("{} {}", m!(WriteProgram), show_length(launcher_length)),
  )?;

  let image_length = source_file.metadata()?.len();
  let mut launcher_payload = LauncherPayload {
    depend: PayloadData {
      offset: 0,
      length: 0,
      hash: 0,
    },
    image: PayloadData {
      offset: launcher_length,
      length: image_length,
      hash: 0,
    },

    exe_path: exe_path.to_string_lossy().to_string(),
    exe_args,
    exe_workdir: options
      .workdir
      .as_ref()
      .map(|s| s.to_string_lossy().to_string()),

    exe_console: options.show_console,
    exe_external: options.external,
    exe_started_time: options.started_time,
    exe_writable: options.writable,
    exe_single_instance: options.single_instance,
  };

  let mut depend_length = 0u64;
  if !options.no_depend
    && let Some((mut depend_file, depend_meta)) = carrier.depend
  {
    on_event(PackEvent::Stage(PackStage::WriteDependencies))?;
    emit_log(
      on_event,
      PackLogKind::Step,
      format!("{} {}", m!(WriteDepend), show_length(depend_meta.length)),
    )?;

    depend_length = depend_meta.length;
    launcher_payload.depend = PayloadData {
      offset: launcher_length,
      length: depend_meta.length,
      hash: depend_meta.hash,
    };
    launcher_payload.image.offset = launcher_payload
      .depend
      .offset
      .saturating_add(depend_meta.length);

    depend_file.seek(SeekFrom::Start(depend_meta.offset))?;
    let mut depend_reader = depend_file.take(depend_meta.length);
    copy(&mut depend_reader, output_file)?;
  }

  on_event(PackEvent::Stage(PackStage::WriteAppImage))?;
  emit_log(
    on_event,
    PackLogKind::Step,
    format!(
      "{} {}",
      m!(WriteImage),
      show_length(launcher_payload.image.length)
    ),
  )?;
  source_file.seek(SeekFrom::Start(0))?;
  // 只记录实际追加到产物中的镜像字节，避免两次读取之间源文件变化造成摘要错配
  launcher_payload.image.hash = copy_and_hash(
    &mut *source_file,
    &mut *output_file,
    launcher_payload.image.length,
  )?;

  on_event(PackEvent::Stage(PackStage::FinalizePayload))?;
  let payload_bytes = to_msgpack_vec(&launcher_payload)
    .map_err(|e| Error::new(ErrorKind::InvalidData, m!(InfoSerializeError, e)))?;
  let payload_offset = launcher_payload
    .image
    .offset
    .saturating_add(launcher_payload.image.length);
  let payload_length = payload_bytes.len() as u64;
  emit_log(
    on_event,
    PackLogKind::Step,
    format!(
      "{} {}: {:?}",
      m!(WriteInfo),
      show_length(payload_length),
      launcher_payload
    ),
  )?;
  output_file.write_all(&payload_bytes)?;

  emit_log(
    on_event,
    PackLogKind::Step,
    format!(
      "{} {}: {}",
      m!(WriteInfoOffset),
      launcher_payload_offset,
      payload_offset
    ),
  )?;
  output_file.seek(SeekFrom::Start(launcher_payload_offset))?;
  output_file.write_all(&payload_offset.to_le_bytes())?;
  output_file.write_all(&payload_length.to_le_bytes())?;

  output_file.flush()?;
  let output_length = output_file.metadata()?.len();
  emit_log(
    on_event,
    PackLogKind::Stage,
    format!(
      "{} {}: {}",
      m!(ProcessComplete),
      show_length(output_length),
      output_path.display()
    ),
  )?;
  on_event(PackEvent::Stage(PackStage::Complete))?;

  Ok(PackReport {
    output_path: output_path.to_path_buf(),
    output_length,
    launcher_length,
    depend_length,
    image_length,
    launcher_payload,
  })
}

/// 发送单条格式化日志事件
fn emit_log<F>(on_event: &mut F, kind: PackLogKind, message: String) -> Result<()>
where
  F: FnMut(PackEvent) -> Result<()>,
{
  on_event(PackEvent::Log { kind, message })
}

/// 判断文件名是否为常见的 Windows 可启动程序或脚本
fn is_candidate_executable(name: &str) -> bool {
  let Some((_, ext)) = name.rsplit_once('.') else {
    return false;
  };
  ext.eq_ignore_ascii_case("exe")
    || ext.eq_ignore_ascii_case("cmd")
    || ext.eq_ignore_ascii_case("bat")
    || ext.eq_ignore_ascii_case("com")
}

/// 扫描源目录或 `.dwarfs` 镜像文件，返回条目数、体积与候选启动程序列表
///
/// `source` 不存在时返回 `ErrorKind::NotFound`。
pub fn scan_source_summary(source: &Path) -> Result<SourceSummary> {
  if source.is_dir() {
    let mut file_count = 0u64;
    let mut dir_count = 0u64;
    let mut symlink_count = 0u64;
    let mut logical_bytes = 0u64;
    let mut candidates = Vec::new();
    let mut seen_inodes = HashSet::new();

    // 使用显式栈遍历目录，防止深层嵌套目录触发调用栈溢出
    let mut stack = vec![(source.to_path_buf(), PathBuf::new())];
    while let Some((fs_dir, rel_dir)) = stack.pop() {
      let entries = match fs::read_dir(&fs_dir) {
        Ok(entries) => entries,
        Err(err) if fs_dir == source => return Err(err),
        // 子目录无权限时跳过该子树，避免整个预览面板失败
        Err(_) => continue,
      };
      for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let fs_path = fs_dir.join(&name);
        let rel_path = if rel_dir.as_os_str().is_empty() {
          PathBuf::from(&name)
        } else {
          rel_dir.join(&name)
        };
        let Ok(meta) = fs::symlink_metadata(&fs_path) else {
          continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
          symlink_count = symlink_count.saturating_add(1);
        } else if ft.is_dir() {
          dir_count = dir_count.saturating_add(1);
          stack.push((fs_path, rel_path));
        } else if ft.is_file() {
          file_count = file_count.saturating_add(1);
          // 硬链接指向同一底层文件时只计一次逻辑体积，与 DwarFS 去重语义一致
          let count_bytes = match file_id::get_file_id(&fs_path) {
            Ok(id) => seen_inodes.insert(id),
            Err(_) => true,
          };
          if count_bytes {
            logical_bytes = logical_bytes.saturating_add(meta.len());
          }
          if candidates.len() < MAX_CANDIDATE_EXECUTABLES && is_candidate_executable(&name_str) {
            candidates.push(normalize_win_rel_path(&rel_path));
          }
        }
      }
    }

    sort_candidates(&mut candidates);
    Ok(SourceSummary {
      kind: SourceKind::Directory,
      file_count,
      dir_count,
      symlink_count,
      logical_bytes,
      archive_bytes: None,
      candidate_executables: candidates,
    })
  } else if source.is_file() {
    let file_len = source.metadata()?.len();
    match scan_dwarfs_segment(source, 0, file_len) {
      Ok(mut summary) => {
        summary.archive_bytes = Some(file_len);
        Ok(summary)
      }
      Err(_) => Ok(SourceSummary {
        kind: SourceKind::RawFile,
        file_count: 1,
        dir_count: 0,
        symlink_count: 0,
        logical_bytes: file_len,
        archive_bytes: Some(file_len),
        candidate_executables: Vec::new(),
      }),
    }
  } else {
    Err(Error::new(ErrorKind::NotFound, m!(NotFoundSource)))
  }
}

/// 扫描文件内 `[offset, offset + length)` 区间的 DwarFS 镜像元数据索引
fn scan_dwarfs_segment(path: &Path, offset: u64, length: u64) -> Result<SourceSummary> {
  let segment = SegmentFile::open(path, offset, length)?;
  let (index, _archive) = Archive::new(segment)?;

  let mut file_count = 0u64;
  let mut dir_count = 0u64;
  let mut symlink_count = 0u64;
  let mut logical_bytes = 0u64;
  let mut seen_inodes = HashSet::new();
  let mut candidates = Vec::new();

  let mut stack = vec![(index.root().to_inode(), String::new(), true)];
  while let Some((inode, rel_path, is_root)) = stack.pop() {
    match inode.classify() {
      InodeKind::Directory(dir) => {
        if !is_root {
          dir_count = dir_count.saturating_add(1);
        }
        for entry in dir.entries() {
          let name = entry.name();
          let child_rel = if rel_path.is_empty() {
            name.to_string()
          } else {
            format!(r"{rel_path}\{name}")
          };
          stack.push((entry.inode(), child_rel, false));
        }
      }
      InodeKind::Symlink(_) => {
        symlink_count = symlink_count.saturating_add(1);
      }
      InodeKind::File(file) => {
        file_count = file_count.saturating_add(1);
        if seen_inodes.insert(file.inode_num()) {
          logical_bytes = logical_bytes.saturating_add(file.as_chunks().total_size());
        }
        if candidates.len() < MAX_CANDIDATE_EXECUTABLES && is_candidate_executable(&rel_path) {
          candidates.push(rel_path);
        }
      }
      _ => {}
    }
  }

  sort_candidates(&mut candidates);
  Ok(SourceSummary {
    kind: SourceKind::DwarfsArchive,
    file_count,
    dir_count,
    symlink_count,
    logical_bytes,
    archive_bytes: Some(length),
    candidate_executables: candidates,
  })
}

/// 将相对路径统一为适合 Windows 镜像内启动配置的表示，根目录直属文件保持纯文件名
fn normalize_win_rel_path(path: &Path) -> String {
  path
    .components()
    .map(|c| c.as_os_str().to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(r"\")
}

/// 候选启动程序排序：优先根目录下的 `.exe`，其次按路径深度和字典序排列
fn sort_candidates(candidates: &mut [String]) {
  candidates.sort_by(|a, b| {
    let depth_a = a.matches('\\').count();
    let depth_b = b.matches('\\').count();
    let is_exe_a = a
      .rsplit_once('.')
      .is_some_and(|(_, e)| e.eq_ignore_ascii_case("exe"));
    let is_exe_b = b
      .rsplit_once('.')
      .is_some_and(|(_, e)| e.eq_ignore_ascii_case("exe"));
    is_exe_b
      .cmp(&is_exe_a)
      .then_with(|| depth_a.cmp(&depth_b))
      .then_with(|| a.cmp(b))
  });
}

/// 逆向解析并校验一个已打包的 WinAppImg `.exe` 或独立的 `.dwarfs` 镜像文件
///
/// - `path` 不存在时返回 `ErrorKind::NotFound`
/// - 既不是包含 `.payload` 的 WinAppImg PE 产物、也不是合法 DwarFS 镜像时返回 `ErrorKind::InvalidData`
pub fn inspect_artifact(path: &Path) -> Result<ArtifactInspection> {
  if !path.is_file() {
    return Err(Error::new(ErrorKind::NotFound, m!(NotFoundSource)));
  }
  let mut file = File::open(path)?;
  let file_size = file.metadata()?.len();

  if let Ok(image) = Image::parse_file(path)
    && let Ok(pe_offset) = find_pe_offset(&image)
    && file_size >= 16
    && pe_offset <= file_size - 16
  {
    file.seek(SeekFrom::Start(pe_offset))?;
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    let payload_offset = u64::from_le_bytes([
      header[0], header[1], header[2], header[3], header[4], header[5], header[6], header[7],
    ]);
    let payload_length = u64::from_le_bytes([
      header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15],
    ]);

    if payload_offset <= file_size && payload_length <= file_size - payload_offset {
      file.seek(SeekFrom::Start(payload_offset))?;
      let mut data = vec![0u8; payload_length as usize];
      file.read_exact(&mut data)?;
      if let Ok(launcher_payload) = from_msgpack::<LauncherPayload>(&data) {
        let subsystem = image.subsystem();
        let mut requires_admin = false;
        let mut version_strings = Vec::new();
        if let Some(res) = image.resource_directory() {
          if let Ok(Some(manifest)) = res.get_manifest() {
            requires_admin = manifest.contains("requireAdministrator");
          }
          if let Ok(Some(ver)) = res.get_version_info() {
            for table in &ver.strings {
              for (k, v) in &table.strings {
                version_strings.push((k.clone(), v.clone()));
              }
            }
            version_strings.sort();
          }
        }

        let depend_valid = if launcher_payload.depend.length == 0 {
          true
        } else {
          launcher_payload.depend.hash(&mut file).unwrap_or(false)
        };
        let image_valid = launcher_payload.image.hash(&mut file).unwrap_or(false);
        let image_summary = scan_dwarfs_segment(
          path,
          launcher_payload.image.offset,
          launcher_payload.image.length,
        )
        .ok();

        return Ok(ArtifactInspection::PackagedExe {
          file_size,
          detail: Box::new(PackagedExeInspection {
            subsystem,
            requires_admin,
            version_strings,
            depend_check: SegmentCheck {
              offset: launcher_payload.depend.offset,
              length: launcher_payload.depend.length,
              expected_hash: launcher_payload.depend.hash,
              hash_valid: depend_valid,
            },
            image_check: SegmentCheck {
              offset: launcher_payload.image.offset,
              length: launcher_payload.image.length,
              expected_hash: launcher_payload.image.hash,
              hash_valid: image_valid,
            },
            launcher_payload,
            image_summary,
          }),
        });
      }
    }
  }

  if let Ok(summary) = scan_dwarfs_segment(path, 0, file_size) {
    return Ok(ArtifactInspection::StandaloneDwarfs { file_size, summary });
  }

  Err(Error::new(
    ErrorKind::InvalidData,
    m!(UnsupportedArtifactFormat, path.display()),
  ))
}

/// 把 [`PackOptions`] 格式化为可在终端直接粘贴运行的等效 `win-appimg-cli` 命令字符串
pub fn format_cli_command(options: &PackOptions, shell: CliShell) -> String {
  let bin = match shell {
    CliShell::Bash => "win-appimg-cli",
    CliShell::PowerShell | CliShell::Cmd => "win-appimg-cli.exe",
  };
  let mut tokens = vec![bin.to_string()];

  let src = if options.source.as_os_str().is_empty() {
    "<SOURCE>".to_string()
  } else {
    options.source.to_string_lossy().to_string()
  };
  let out = if options.output.as_os_str().is_empty() {
    "<OUTPUT>".to_string()
  } else {
    options.output.to_string_lossy().to_string()
  };
  tokens.push(quote_arg(&src, shell));
  tokens.push(quote_arg(&out, shell));

  if let Some(workdir) = &options.workdir
    && !workdir.as_os_str().is_empty()
  {
    tokens.push("-w".to_string());
    tokens.push(quote_arg(&workdir.to_string_lossy(), shell));
  }

  if options.compress_level != default_compress_level(options.use_mkdwarfs) {
    tokens.push("-c".to_string());
    tokens.push(options.compress_level.to_string());
  }
  if options.external {
    tokens.push("-e".to_string());
  }
  if options.no_depend {
    tokens.push("--no-depend".to_string());
  }
  if options.show_console {
    tokens.push("--show-console".to_string());
  }
  if options.req_admin {
    tokens.push("--req-admin".to_string());
  }
  if options.single_instance {
    tokens.push("--single-instance".to_string());
  }
  if options.copy_info {
    tokens.push("--copy-info".to_string());
  }
  if options.copy_icon {
    tokens.push("--copy-icon".to_string());
  }
  for (key, value) in &options.set_info {
    if !key.is_empty() {
      tokens.push("--set-info".to_string());
      tokens.push(quote_arg(&format!("{key}={value}"), shell));
    }
  }
  if let Some(icon) = &options.set_icon
    && !icon.as_os_str().is_empty()
  {
    tokens.push("--set-icon".to_string());
    tokens.push(quote_arg(&icon.to_string_lossy(), shell));
  }
  if let Some(manifest) = &options.set_manifest
    && !manifest.as_os_str().is_empty()
  {
    tokens.push("--set-manifest".to_string());
    tokens.push(quote_arg(&manifest.to_string_lossy(), shell));
  }
  if options.use_mkdwarfs {
    tokens.push("--use-mkdwarfs".to_string());
  }
  if options.started_time != 0 {
    tokens.push("--started-time".to_string());
    tokens.push(options.started_time.to_string());
  }
  match options.writable {
    WritableType::None => {}
    WritableType::Save => tokens.push("--write".to_string()),
    WritableType::Temp => tokens.push("--write-temp".to_string()),
    WritableType::Memory => tokens.push("--write-memory".to_string()),
  }

  tokens.push("--".to_string());
  if options.command.is_empty() {
    tokens.push("<COMMAND>".to_string());
  } else {
    for arg in &options.command {
      tokens.push(quote_arg(arg, shell));
    }
  }

  tokens.join(" ")
}

/// 按目标 Shell 的词法规则对单个命令行参数加引号转义
fn quote_arg(arg: &str, shell: CliShell) -> String {
  if !arg.is_empty()
    && arg
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '+'))
  {
    return arg.to_string();
  }
  match shell {
    CliShell::Bash => format!("'{}'", arg.replace('\'', r"'\''")),
    CliShell::PowerShell => format!("'{}'", arg.replace('\'', "''")),
    CliShell::Cmd => format!("\"{}\"", arg.replace('"', "\"\"")),
  }
}

/// 将用户在单行输入框中粘贴的命令行字符串切分为独立参数列表
///
/// 支持双引号与单引号包裹含空格的参数（如 `cmd /c start "{}\my dir\start.cmd"`），
/// 反斜杠在非引号或双引号内的 `\"` 处转义引号，普通 Windows 路径反斜杠（如 `C:\dir\a.cmd`）原样保留。
pub fn split_command_line(line: &str) -> Vec<String> {
  let mut args = Vec::new();
  let mut current = String::new();
  let mut in_token = false;
  let mut quote: Option<char> = None;
  let mut chars = line.chars().peekable();

  while let Some(ch) = chars.next() {
    match quote {
      Some(q) => {
        if ch == '\\' && q == '"' && chars.peek() == Some(&'"') {
          current.push(chars.next().unwrap());
        } else if ch == q {
          quote = None;
        } else {
          current.push(ch);
        }
      }
      None => {
        if ch.is_whitespace() {
          if in_token {
            args.push(std::mem::take(&mut current));
            in_token = false;
          }
        } else if ch == '"' || ch == '\'' {
          in_token = true;
          quote = Some(ch);
        } else if ch == '\\' && chars.peek() == Some(&'"') {
          in_token = true;
          current.push(chars.next().unwrap());
        } else {
          in_token = true;
          current.push(ch);
        }
      }
    }
  }

  if in_token {
    args.push(current);
  }
  args
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::payload::PAYLOAD_PLACEHOLDER;
  use tempfile::TempDir;

  /// 构造一个带 `.payload` 段与默认 UAC 清单资源的最小合法 PE64 启动器映像，供跨平台端到端打包测试使用
  fn build_stub_launcher_pe(dir: &Path) -> PathBuf {
    let align_up = |val: usize, align: usize| (val + align - 1) & !(align - 1);

    let dos_header_size = 0x40usize;
    let nt_headers_offset = dos_header_size;
    // Signature(4) + FileHeader(20) + OptionalHeader64(240) = 264
    let nt_headers_size = 4 + 20 + 240;
    // 2 个节表项：.text 与 .payload，每项 40 字节
    let section_table_size = 2 * 40;
    let headers_size = align_up(
      nt_headers_offset + nt_headers_size + section_table_size,
      0x200,
    );
    let text_raw_offset = headers_size;
    let text_raw_size = 0x200usize;
    let payload_raw_offset = text_raw_offset + text_raw_size;
    let payload_raw_size = 0x200usize;
    let total_size = payload_raw_offset + payload_raw_size;

    let mut pe = vec![0u8; total_size];
    // DOS 头：`MZ` 与 `e_lfanew`
    pe[0..2].copy_from_slice(b"MZ");
    pe[0x3C..0x40].copy_from_slice(&(nt_headers_offset as u32).to_le_bytes());

    // PE 签名：`PE\0\0`
    let mut pos = nt_headers_offset;
    pe[pos..pos + 4].copy_from_slice(b"PE\0\0");
    pos += 4;

    // COFF FileHeader：Machine=AMD64(0x8664), NumberOfSections=2, SizeOfOptionalHeader=240, Characteristics=0x0022
    pe[pos..pos + 2].copy_from_slice(&0x8664u16.to_le_bytes());
    pe[pos + 2..pos + 4].copy_from_slice(&2u16.to_le_bytes());
    pe[pos + 16..pos + 18].copy_from_slice(&240u16.to_le_bytes());
    pe[pos + 18..pos + 20].copy_from_slice(&0x0022u16.to_le_bytes());
    pos += 20;

    // OptionalHeader64：Magic=PE32+(0x20B), SectionAlignment=0x1000, FileAlignment=0x200,
    // SizeOfImage=0x3000, SizeOfHeaders=headers_size, Subsystem=WINDOWS_GUI(2), NumberOfRvaAndSizes=16
    pe[pos..pos + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
    pe[pos + 16..pos + 20].copy_from_slice(&0x1000u32.to_le_bytes());
    pe[pos + 20..pos + 24].copy_from_slice(&0x1000u32.to_le_bytes());
    pe[pos + 24..pos + 32].copy_from_slice(&0x0000_0001_4000_0000u64.to_le_bytes());
    pe[pos + 32..pos + 36].copy_from_slice(&0x1000u32.to_le_bytes());
    pe[pos + 36..pos + 40].copy_from_slice(&0x0200u32.to_le_bytes());
    pe[pos + 40..pos + 42].copy_from_slice(&6u16.to_le_bytes());
    pe[pos + 48..pos + 50].copy_from_slice(&6u16.to_le_bytes());
    pe[pos + 56..pos + 60].copy_from_slice(&0x3000u32.to_le_bytes());
    pe[pos + 60..pos + 64].copy_from_slice(&(headers_size as u32).to_le_bytes());
    pe[pos + 68..pos + 70].copy_from_slice(&SUBSYSTEM_WINDOWS_GUI.to_le_bytes());
    pe[pos + 108..pos + 112].copy_from_slice(&16u32.to_le_bytes());
    pos += 240;

    // 节 1：`.text`（RVA 0x1000）
    pe[pos..pos + 5].copy_from_slice(b".text");
    pe[pos + 8..pos + 12].copy_from_slice(&16u32.to_le_bytes());
    pe[pos + 12..pos + 16].copy_from_slice(&0x1000u32.to_le_bytes());
    pe[pos + 16..pos + 20].copy_from_slice(&(text_raw_size as u32).to_le_bytes());
    pe[pos + 20..pos + 24].copy_from_slice(&(text_raw_offset as u32).to_le_bytes());
    pe[pos + 36..pos + 40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
    pos += 40;

    // 节 2：`.payload`（RVA 0x2000，存放 16 字节占位符）
    pe[pos..pos + 8].copy_from_slice(b".payload");
    pe[pos + 8..pos + 12].copy_from_slice(&16u32.to_le_bytes());
    pe[pos + 12..pos + 16].copy_from_slice(&0x2000u32.to_le_bytes());
    pe[pos + 16..pos + 20].copy_from_slice(&(payload_raw_size as u32).to_le_bytes());
    pe[pos + 20..pos + 24].copy_from_slice(&(payload_raw_offset as u32).to_le_bytes());
    pe[pos + 36..pos + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());

    pe[payload_raw_offset..payload_raw_offset + 16].copy_from_slice(PAYLOAD_PLACEHOLDER);

    // 用 editpe 写入初始 asInvoker 清单资源，确保 `--req-admin` 在跨平台测试中可完整覆盖
    let mut img = Image::parse(&pe).expect("最小 PE64 桩应能被 editpe 解析");
    let mut res = ResourceDirectory::default();
    res
      .set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8"?><assembly manifestVersion="1.0"><trustInfo><security><requestedPrivileges><requestedExecutionLevel level="asInvoker"/></requestedPrivileges></security></trustInfo></assembly>"#,
      )
      .unwrap();
    img.set_resource_directory(res).unwrap();

    let launcher_path = dir.join("launcher.exe");
    let mut out = File::create(&launcher_path).unwrap();
    img.write_writer(&mut out).unwrap();
    launcher_path
  }

  fn temp_workspace() -> TempDir {
    tempfile::tempdir().unwrap()
  }

  #[test]
  fn set_version_parses_valid_and_invalid_segments() {
    let mut ver = VersionU32::default();
    set_version("1.2.3.4", &mut ver);
    // major = 1<<16 | 2, minor = 3<<16 | 4
    assert_eq!((ver.major, ver.minor), (0x0001_0002, 0x0003_0004));

    // 溢出与非数字段按 0 处理，超过 4 段的部分截断忽略
    set_version("65536.bad.7.8.9", &mut ver);
    assert_eq!((ver.major, ver.minor), (0x0000_0000, 0x0007_0008));
  }

  #[test]
  fn ensure_exe_extension_is_case_insensitive_and_idempotent() {
    assert_eq!(
      ensure_exe_extension(PathBuf::from("dist/MyApp")),
      PathBuf::from("dist/MyApp.exe")
    );
    assert_eq!(
      ensure_exe_extension(PathBuf::from("dist/MyApp.EXE")),
      PathBuf::from("dist/MyApp.EXE")
    );
  }

  #[test]
  fn parse_info_pair_validates_key_and_separator() {
    assert_eq!(
      parse_info_pair("ProductName=WinAppImg").unwrap(),
      ("ProductName".to_string(), "WinAppImg".to_string())
    );
    // 值中包含 `=`（如参数串）应当全部归入 value
    assert_eq!(
      parse_info_pair("Comments=a=b=c").unwrap(),
      ("Comments".to_string(), "a=b=c".to_string())
    );
    // 缺少 `=` 或键名为空都必须拒绝
    assert_eq!(
      parse_info_pair("NoEquals").unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    assert_eq!(
      parse_info_pair("=EmptyKey").unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
  }

  #[test]
  fn split_command_line_preserves_windows_backslashes_and_quoted_spaces() {
    let parsed = split_command_line(r#"cmd /c start "{}\my app\start.cmd" --title="Hello World""#);
    // Windows 路径中的 `\` 不能被吞掉，引号包裹的空格路径必须保持为单个参数
    assert_eq!(
      parsed,
      vec![
        "cmd",
        "/c",
        "start",
        r"{}\my app\start.cmd",
        "--title=Hello World"
      ]
    );
  }

  #[test]
  fn format_cli_command_matches_cli_flags_across_shells() {
    let opts = PackOptions {
      source: PathBuf::from("my app"),
      output: PathBuf::from("dist/MyApp"),
      command: vec![
        "cmd".to_string(),
        "/c".to_string(),
        r"{}\start.cmd".to_string(),
      ],
      workdir: Some(PathBuf::from("data")),
      compress_level: 7,
      external: true,
      no_depend: true,
      show_console: true,
      req_admin: true,
      single_instance: true,
      copy_info: false,
      copy_icon: false,
      set_info: vec![("ProductName".to_string(), "My App".to_string())],
      set_icon: None,
      set_manifest: None,
      use_mkdwarfs: false,
      started_time: 5,
      writable: WritableType::Memory,
    };

    let bash_cmd = format_cli_command(&opts, CliShell::Bash);
    assert_eq!(
      bash_cmd,
      r"win-appimg-cli 'my app' dist/MyApp -w data -c 7 -e --no-depend --show-console --req-admin --single-instance --set-info 'ProductName=My App' --started-time 5 --write-memory -- cmd /c '{}\start.cmd'"
    );

    let ps_cmd = format_cli_command(&opts, CliShell::PowerShell);
    assert!(ps_cmd.starts_with("win-appimg-cli.exe 'my app' dist/MyApp"));
    assert!(ps_cmd.ends_with(r"-- cmd /c '{}\start.cmd'"));
  }

  #[test]
  fn pack_with_carrier_end_to_end_and_inspect_roundtrip() {
    let dir = temp_workspace();
    let launcher = build_stub_launcher_pe(dir.path());

    // 构造模拟的依赖镜像与源应用目录
    let dep_src = dir.path().join("dep_src");
    fs::create_dir_all(&dep_src).unwrap();
    fs::write(dep_src.join("install.cmd"), b"@echo off").unwrap();
    let depend_dwarfs = dir.path().join("depend.dwarfs");
    dwarfs_enc::Packer::from(
      &dep_src,
      File::create(&depend_dwarfs).unwrap(),
      dwarfs_enc::CompressParam::Zstd(1),
    )
    .unwrap()
    .finish()
    .unwrap();

    let app_dir = dir.path().join("myapp");
    fs::create_dir_all(app_dir.join("bin")).unwrap();
    fs::write(app_dir.join("app.exe"), b"stub exe payload").unwrap();
    fs::write(app_dir.join("bin").join("helper.cmd"), b"@echo helper").unwrap();

    let summary = scan_source_summary(&app_dir).unwrap();
    // 应识别出目录类型及其中两个可启动候选文件，且根目录下的 app.exe 排在第一位
    assert_eq!(summary.kind, SourceKind::Directory);
    assert_eq!(summary.file_count, 2);
    assert_eq!(summary.dir_count, 1);
    assert_eq!(summary.candidate_executables[0], "app.exe");

    let output_base = dir.path().join("out").join("MyApp");
    let opts = PackOptions {
      source: app_dir,
      output: output_base,
      command: vec!["app.exe".to_string(), r"{}\conf.ini".to_string()],
      workdir: Some(PathBuf::from(".")),
      compress_level: 3,
      external: false,
      no_depend: false,
      show_console: true,
      req_admin: true,
      single_instance: true,
      copy_info: false,
      copy_icon: false,
      set_info: vec![
        ("ProductName".to_string(), "DemoApp".to_string()),
        ("FileVersion".to_string(), "2.4.6.8".to_string()),
      ],
      set_icon: None,
      set_manifest: None,
      use_mkdwarfs: false,
      started_time: 4,
      writable: WritableType::Save,
    };

    let carrier = PayloadCarrier::Standalone {
      launcher,
      depend: Some(depend_dwarfs),
    };
    let mut stages = Vec::new();
    let report = pack_with_carrier(&opts, &carrier, &mut |ev| {
      if let PackEvent::Stage(stage) = ev {
        stages.push(stage);
      }
      Ok(())
    })
    .unwrap();

    // 输出路径应自动补上 .exe 且经历全部核心阶段
    assert_eq!(report.output_path, dir.path().join("out").join("MyApp.exe"));
    assert!(report.output_path.is_file());
    assert!(stages.contains(&PackStage::Complete));

    // 逆向检查生成的 .exe，所有 PE 属性、XXH3 摘要与 LauncherPayload 字段必须完整吻合
    let ArtifactInspection::PackagedExe { detail, .. } =
      inspect_artifact(&report.output_path).unwrap()
    else {
      panic!("产物必须被识别为 PackagedExe");
    };
    assert_eq!(detail.subsystem, SUBSYSTEM_WINDOWS_CUI);
    assert!(detail.requires_admin);
    assert!(detail.depend_check.hash_valid);
    assert!(detail.image_check.hash_valid);
    assert_eq!(detail.launcher_payload.exe_path, "app.exe");
    assert_eq!(
      detail.launcher_payload.exe_args,
      vec![r"{}\conf.ini".to_string()]
    );
    assert_eq!(detail.launcher_payload.exe_workdir.as_deref(), Some("."));
    assert_eq!(detail.launcher_payload.exe_started_time, 4);
    assert_eq!(detail.launcher_payload.exe_writable, WritableType::Save);
    assert!(detail.launcher_payload.exe_single_instance);
    assert!(
      detail
        .version_strings
        .contains(&("ProductName".to_string(), "DemoApp".to_string()))
    );
    assert_eq!(detail.image_summary.as_ref().unwrap().file_count, 2);
  }

  #[test]
  fn pack_with_carrier_cleans_up_output_on_cancellation() {
    let dir = temp_workspace();
    let launcher = build_stub_launcher_pe(dir.path());
    let app_dir = dir.path().join("app");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("app.exe"), b"stub").unwrap();

    let output = dir.path().join("cancelled.exe");
    let opts = PackOptions {
      source: app_dir,
      output: output.clone(),
      command: vec!["app.exe".to_string()],
      no_depend: true,
      ..PackOptions::default()
    };
    let carrier = PayloadCarrier::Standalone {
      launcher,
      depend: None,
    };

    // 在写出镜像阶段模拟用户点击取消，不能在磁盘残留半成品 .exe
    let err = pack_with_carrier(&opts, &carrier, &mut |ev| {
      if matches!(ev, PackEvent::Stage(PackStage::WriteAppImage)) {
        return Err(cancelled_error());
      }
      Ok(())
    })
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert!(!output.exists());
  }

  #[test]
  fn pack_rejects_invalid_inputs_early() {
    let dir = temp_workspace();
    let launcher = build_stub_launcher_pe(dir.path());
    let carrier = PayloadCarrier::Standalone {
      launcher,
      depend: None,
    };

    // 非法压缩等级
    let bad_level = PackOptions {
      source: dir.path().to_path_buf(),
      output: dir.path().join("a.exe"),
      command: vec!["a.exe".to_string()],
      compress_level: 23,
      no_depend: true,
      ..PackOptions::default()
    };
    assert_eq!(
      pack_with_carrier(&bad_level, &carrier, &mut |_| Ok(()))
        .unwrap_err()
        .kind(),
      ErrorKind::InvalidInput
    );

    // 缺少启动命令
    let empty_cmd = PackOptions {
      source: dir.path().to_path_buf(),
      output: dir.path().join("a.exe"),
      command: Vec::new(),
      no_depend: true,
      ..PackOptions::default()
    };
    assert_eq!(
      pack_with_carrier(&empty_cmd, &carrier, &mut |_| Ok(()))
        .unwrap_err()
        .kind(),
      ErrorKind::InvalidInput
    );
  }

  #[test]
  fn resolve_compress_level_applies_mode_defaults_and_bounds() {
    // 内置 ZSTD 模式默认 22，有效范围 1..=22
    assert_eq!(resolve_compress_level(None, false).unwrap(), 22);
    assert_eq!(resolve_compress_level(Some(1), false).unwrap(), 1);
    assert_eq!(resolve_compress_level(Some(22), false).unwrap(), 22);
    assert_eq!(
      resolve_compress_level(Some(0), false).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    assert_eq!(
      resolve_compress_level(Some(23), false).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );

    // --use-mkdwarfs 模式默认 7，有效范围 1..=9
    assert_eq!(resolve_compress_level(None, true).unwrap(), 7);
    assert_eq!(resolve_compress_level(Some(1), true).unwrap(), 1);
    assert_eq!(resolve_compress_level(Some(9), true).unwrap(), 9);
    assert_eq!(
      resolve_compress_level(Some(0), true).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    assert_eq!(
      resolve_compress_level(Some(10), true).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
    assert_eq!(
      resolve_compress_level(Some(22), true).unwrap_err().kind(),
      ErrorKind::InvalidInput
    );
  }

  #[test]
  fn format_cli_command_omits_compress_flag_at_each_mode_default() {
    // 内置 ZSTD 在默认 22 时省略 `-c`，非 22（如 7）时显式输出 `-c 7`
    let builtin_def = PackOptions {
      source: PathBuf::from("myapp"),
      output: PathBuf::from("dist/MyApp"),
      command: vec!["app.exe".to_string()],
      compress_level: 22,
      use_mkdwarfs: false,
      ..PackOptions::default()
    };
    assert_eq!(
      format_cli_command(&builtin_def, CliShell::Bash),
      "win-appimg-cli myapp dist/MyApp -- app.exe"
    );

    // --use-mkdwarfs 在默认 7 时省略 `-c`，改为 6 或 8 时显式输出 `-c`
    let mk_def = PackOptions {
      compress_level: 7,
      use_mkdwarfs: true,
      ..builtin_def.clone()
    };
    assert_eq!(
      format_cli_command(&mk_def, CliShell::Bash),
      "win-appimg-cli myapp dist/MyApp --use-mkdwarfs -- app.exe"
    );

    let mk_eight = PackOptions {
      compress_level: 8,
      use_mkdwarfs: true,
      ..builtin_def
    };
    assert_eq!(
      format_cli_command(&mk_eight, CliShell::Bash),
      "win-appimg-cli myapp dist/MyApp -c 8 --use-mkdwarfs -- app.exe"
    );
  }

  #[test]
  fn pack_with_carrier_enforces_mkdwarfs_bounds_and_emits_lzma_warning() {
    let dir = temp_workspace();
    let launcher = build_stub_launcher_pe(dir.path());
    let app_dir = dir.path().join("app");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("app.exe"), b"stub").unwrap();

    let carrier = PayloadCarrier::Standalone {
      launcher,
      depend: None,
    };

    // --use-mkdwarfs 下传入 10 必须立即以 InvalidInput 拒绝
    let out_of_range = PackOptions {
      source: app_dir.clone(),
      output: dir.path().join("bad.exe"),
      command: vec!["app.exe".to_string()],
      compress_level: 10,
      use_mkdwarfs: true,
      no_depend: true,
      ..PackOptions::default()
    };
    let err = pack_with_carrier(&out_of_range, &carrier, &mut |_| Ok(())).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains("1..=9"));

    // --use-mkdwarfs 下等级 8 应在调用 mkdwarfs 前发出 LZMA 不支持兼容模式的 Warning 日志
    let lzma_opts = PackOptions {
      compress_level: 8,
      ..out_of_range.clone()
    };
    let mut warnings_at_8 = Vec::new();
    let _ = pack_with_carrier(&lzma_opts, &carrier, &mut |ev| {
      if let PackEvent::Log {
        kind: PackLogKind::Warning,
        message,
      } = ev
      {
        warnings_at_8.push(message);
        // 捕获到警告后主动中断，避免测试结果受宿主是否安装 mkdwarfs 影响
        return Err(cancelled_error());
      }
      Ok(())
    });
    assert_eq!(warnings_at_8.len(), 1);
    assert!(warnings_at_8[0].contains("LZMA"));

    // --use-mkdwarfs 下默认等级 7 不应触发 LZMA 警告
    let default_mk_opts = PackOptions {
      compress_level: 7,
      ..out_of_range
    };
    let mut warnings_at_7 = Vec::new();
    let _ = pack_with_carrier(&default_mk_opts, &carrier, &mut |ev| {
      if let PackEvent::Log { kind, message } = ev {
        if kind == PackLogKind::Warning {
          warnings_at_7.push(message);
        } else if kind == PackLogKind::Stage {
          return Err(cancelled_error());
        }
      }
      Ok(())
    });
    assert!(warnings_at_7.is_empty());
  }
}
