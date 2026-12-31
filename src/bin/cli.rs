use std::{io::Result, path::PathBuf};

use clap::Parser;
use win_appimg::{
  include_lang,
  pack::{PackEvent, PackOptions, pack, parse_info_pair, resolve_compress_level},
  payload::WritableType,
};

include_lang!();

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
  name = env!("CARGO_PKG_NAME"),
  version = concat!("v", env!("CARGO_PKG_VERSION")),
  about = m!(About),
  long_about = m!(LongAbout, env!("CARGO_PKG_NAME"))
)]
/// `cli` 的命令行参数
struct Args {
  /// 源文件路径
  #[arg(help = m!(Source))]
  source: PathBuf,
  /// 输出文件路径
  #[arg(help = m!(Output))]
  output: PathBuf,
  /// 启动命令，参数中的 `{}` 会在运行时替换为应用根目录
  #[arg(last = true, help = m!(Command))]
  command: Vec<String>,
  /// 工作目录
  #[arg(short, long, value_name = "DIR", help = m!(Workdir))]
  workdir: Option<PathBuf>,
  /// 压缩等级（内置 ZSTD 为 1-22 默认 22；`--use-mkdwarfs` 为 1-9 默认 7）
  #[arg(
    short,
    long,
    value_name = "LEVEL",
    allow_hyphen_values = true,
    help = m!(CompressLevel)
  )]
  compress_level: Option<i32>,
  /// 启动外部程序
  #[arg(short, long, help = m!(External))]
  external: bool,

  /// 不打包依赖
  #[arg(long, help = m!(NoDepend))]
  no_depend: bool,
  /// 显示控制台
  #[arg(long, help = m!(ShowConsole))]
  show_console: bool,
  /// 请求管理员权限
  #[arg(long, help = m!(ReqAdmin))]
  req_admin: bool,
  /// 单实例运行，检测到已有实例在运行时阻止重复启动
  #[arg(long, help = m!(SingleInstance))]
  single_instance: bool,

  /// 复制启动程序信息
  #[arg(long, help = m!(CopyInfo))]
  copy_info: bool,
  /// 复制启动程序图标
  #[arg(long, help = m!(CopyIcon))]
  copy_icon: bool,
  /// 设置信息
  #[arg(long, value_name = "KEY=VALUE", help = m!(SetInfo))]
  set_info: Option<Vec<String>>,
  /// 设置图标
  #[arg(long, value_name = "FILE", help = m!(SetIcon))]
  set_icon: Option<String>,
  /// 设置清单
  #[arg(long, value_name = "FILE", hide_short_help = true, help = m!(SetManifest))]
  set_manifest: Option<PathBuf>,

  /// 使用 mkdwarfs 构建镜像
  #[arg(long, help = m!(UseMkdwarfs))]
  use_mkdwarfs: bool,

  /// 判断为启动成功时间
  #[arg(
    long,
    value_name = "SECOND",
    default_value_t = 0,
    hide_short_help = true,
    help = m!(StartedTime)
  )]
  started_time: u16,

  /// 保存可写层
  #[arg(long, help = m!(Write))]
  write: bool,
  /// 临时可写层
  #[arg(long, hide_short_help = true, help = m!(WriteTemp))]
  write_temp: bool,
  /// 内存可写层
  #[arg(long, hide_short_help = true, help = m!(WriteMemory))]
  write_memory: bool,
}

/// 把源目录 / 源镜像打包成可自启动的 Windows 应用镜像
///
/// 流程：构建 DwarFS 镜像 → 复制内嵌的启动程序 → 写入资源与信息 →
/// 追加依赖包、镜像与启动信息 → 把信息偏移写回 `.payload` 段。
fn main() -> Result<()> {
  init_lang();
  let args = Args::parse();
  let compress_level = resolve_compress_level(args.compress_level, args.use_mkdwarfs)?;

  let set_info = match args.set_info {
    Some(entries) => entries
      .iter()
      .map(|s| parse_info_pair(s))
      .collect::<Result<Vec<_>>>()?,
    None => Vec::new(),
  };

  let options = PackOptions {
    source: args.source,
    output: args.output,
    command: args.command,
    workdir: args.workdir,
    compress_level,
    external: args.external,
    no_depend: args.no_depend,
    show_console: args.show_console,
    req_admin: args.req_admin,
    single_instance: args.single_instance,
    copy_info: args.copy_info,
    copy_icon: args.copy_icon,
    set_info,
    set_icon: args.set_icon.map(PathBuf::from),
    set_manifest: args.set_manifest,
    use_mkdwarfs: args.use_mkdwarfs,
    started_time: args.started_time,
    writable: if args.write {
      WritableType::Save
    } else if args.write_temp {
      WritableType::Temp
    } else if args.write_memory {
      WritableType::Memory
    } else {
      WritableType::None
    },
  };

  pack(&options, |event| {
    if let PackEvent::Log { kind, message } = event {
      println!("{} {message}", kind.cli_prefix());
    }
    Ok(())
  })?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use editpe::types::VersionU32;
  use std::io::ErrorKind;
  use win_appimg::pack::{
    DEFAULT_COMPRESS_LEVEL, MKDWARFS_DEFAULT_COMPRESS_LEVEL, ensure_exe_extension, set_version,
  };

  /// 解析版本号字符串，返回 `(major, minor)`
  fn version_of(string: &str) -> (u32, u32) {
    let mut version = VersionU32::default();
    set_version(string, &mut version);
    (version.major, version.minor)
  }

  #[test]
  fn set_version_full_four_parts() {
    // a.b.c.d -> major = a << 16 | b, minor = c << 16 | d
    assert_eq!(version_of("1.2.3.4"), (0x0001_0002, 0x0003_0004));
    assert_eq!(version_of("0.0.0.0"), (0, 0));
  }

  #[test]
  fn set_version_missing_parts_default_to_zero() {
    assert_eq!(version_of("1"), (0x0001_0000, 0));
    assert_eq!(version_of("1.2"), (0x0001_0002, 0));
    assert_eq!(version_of("1.2.3"), (0x0001_0002, 0x0003_0000));
  }

  #[test]
  fn set_version_rejects_invalid_segments() {
    // 非法段按 0 处理，不会 panic
    assert_eq!(version_of(""), (0, 0));
    assert_eq!(version_of("a.b.c.d"), (0, 0));
    assert_eq!(version_of("1.x.3.4"), (0x0001_0000, 0x0003_0004));
    assert_eq!(version_of("-1.2.3.4"), (0x0000_0002, 0x0003_0004));
  }

  #[test]
  fn set_version_truncates_to_four_parts() {
    assert_eq!(version_of("1.2.3.4.5"), (0x0001_0002, 0x0003_0004));
    assert_eq!(version_of("1.2.3.4.5.6"), (0x0001_0002, 0x0003_0004));
  }

  #[test]
  fn set_version_handles_overflowing_segments() {
    // u16 溢出时按 0 处理
    assert_eq!(version_of("65536.1.2.3"), (0x0000_0001, 0x0002_0003));
    assert_eq!(version_of("70000"), (0, 0));
  }

  #[test]
  fn set_version_max_u16() {
    assert_eq!(
      version_of("65535.65535.65535.65535"),
      (0xFFFF_FFFF, 0xFFFF_FFFF)
    );
  }

  #[test]
  fn ensure_exe_extension_appends_to_bare_name() {
    assert_eq!(
      ensure_exe_extension(PathBuf::from("app")),
      PathBuf::from("app.exe")
    );
    assert_eq!(
      ensure_exe_extension(PathBuf::from("dir/app")),
      PathBuf::from("dir/app.exe")
    );
  }

  #[test]
  fn ensure_exe_extension_keeps_exe() {
    assert_eq!(
      ensure_exe_extension(PathBuf::from("app.exe")),
      PathBuf::from("app.exe")
    );
    assert_eq!(
      ensure_exe_extension(PathBuf::from("app.Exe")),
      PathBuf::from("app.Exe")
    );
    assert_eq!(
      ensure_exe_extension(PathBuf::from("app.EXE")),
      PathBuf::from("app.EXE")
    );
  }

  #[test]
  fn ensure_exe_extension_appends_to_other_extension() {
    assert_eq!(
      ensure_exe_extension(PathBuf::from("app.bin")),
      PathBuf::from("app.bin.exe")
    );
  }

  #[test]
  fn ensure_exe_extension_keeps_parent_directory() {
    assert_eq!(
      ensure_exe_extension(PathBuf::from("out/dir/app")),
      PathBuf::from("out/dir/app.exe")
    );
  }

  #[test]
  fn ensure_exe_extension_handles_degenerate_paths() {
    // 这些路径没有可替换的文件名，不应 panic，只会得到一个纯扩展名
    assert_eq!(
      ensure_exe_extension(PathBuf::from("")),
      PathBuf::from(".exe")
    );
    // 结尾的分隔符会被当作文件名的一部分剥离
    assert_eq!(
      ensure_exe_extension(PathBuf::from("out/app/")),
      PathBuf::from("out/app.exe")
    );
  }

  #[test]
  fn ensure_exe_extension_is_idempotent() {
    for name in ["app", "app.exe", "app.bin"] {
      let once = ensure_exe_extension(PathBuf::from(name));
      assert_eq!(ensure_exe_extension(once.clone()), once);
    }
  }

  #[test]
  fn cli_compress_level_resolves_mode_specific_defaults_and_ranges() {
    // 未开启 --use-mkdwarfs 时默认等级为 22，有效范围 1..=22
    let builtin_default =
      Args::try_parse_from(["win-appimg-cli", "src", "out", "--", "app.exe"]).unwrap();
    assert_eq!(
      resolve_compress_level(builtin_default.compress_level, builtin_default.use_mkdwarfs).unwrap(),
      DEFAULT_COMPRESS_LEVEL
    );

    // 开启 --use-mkdwarfs 且未传 -c 时默认等级应自动切换为 7
    let mk_default = Args::try_parse_from([
      "win-appimg-cli",
      "src",
      "out",
      "--use-mkdwarfs",
      "--",
      "app.exe",
    ])
    .unwrap();
    assert_eq!(
      resolve_compress_level(mk_default.compress_level, mk_default.use_mkdwarfs).unwrap(),
      MKDWARFS_DEFAULT_COMPRESS_LEVEL
    );

    // --use-mkdwarfs 下 1..=9 合法，10 及以上或 <= 0 必须被拒绝
    let mk_nine = Args::try_parse_from([
      "win-appimg-cli",
      "src",
      "out",
      "--use-mkdwarfs",
      "-c",
      "9",
      "--",
      "app.exe",
    ])
    .unwrap();
    assert_eq!(
      resolve_compress_level(mk_nine.compress_level, mk_nine.use_mkdwarfs).unwrap(),
      9
    );

    let mk_ten = Args::try_parse_from([
      "win-appimg-cli",
      "src",
      "out",
      "--use-mkdwarfs",
      "-c",
      "10",
      "--",
      "app.exe",
    ])
    .unwrap();
    assert_eq!(
      resolve_compress_level(mk_ten.compress_level, mk_ten.use_mkdwarfs)
        .unwrap_err()
        .kind(),
      ErrorKind::InvalidInput
    );

    // 负数或超出 22 的等级同样返回 InvalidInput
    let neg =
      Args::try_parse_from(["win-appimg-cli", "src", "out", "-c", "-1", "--", "app.exe"]).unwrap();
    assert_eq!(
      resolve_compress_level(neg.compress_level, neg.use_mkdwarfs)
        .unwrap_err()
        .kind(),
      ErrorKind::InvalidInput
    );
  }

  #[test]
  fn cli_parses_single_instance_flag() {
    let default_args =
      Args::try_parse_from(["win-appimg-cli", "src", "out", "--", "app.exe"]).unwrap();
    assert!(!default_args.single_instance);

    let enabled_args = Args::try_parse_from([
      "win-appimg-cli",
      "src",
      "out",
      "--single-instance",
      "--",
      "app.exe",
    ])
    .unwrap();
    assert!(enabled_args.single_instance);
  }
}
