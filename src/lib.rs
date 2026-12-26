pub mod dwarfs;
pub mod dwarfs_enc;
pub mod pack;
pub mod payload;
pub mod runtime_versions;
#[cfg(windows)]
pub mod win;

use std::{
  io::{Error, ErrorKind, Result},
  path::{Path, PathBuf},
  sync::atomic::{AtomicUsize, Ordering},
};

use path_clean::PathClean;

include_lang!();

/// 支持的界面语言
///
/// 枚举值与 `I18N_MSG` 的第二维下标一一对应，改动时需要保持同步。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
  /// 英语
  En = 0,
  /// 简体中文
  ZhCn = 1,
}

impl Lang {
  /// 将内部原子存储的下标还原为 [`Lang`]
  ///
  /// 非法下标回退为 [`Lang::En`]，保证查表永不越界。
  #[inline]
  pub const fn from_index(index: usize) -> Self {
    match index {
      1 => Self::ZhCn,
      _ => Self::En,
    }
  }
}

/// 当前使用的语言下标，由 [`init_lang`] 在启动时设置，也可通过 [`set_lang`] 在运行时原子切换
static LANG: AtomicUsize = AtomicUsize::new(Lang::En as usize);

/// 获取当前生效的界面语言
#[inline]
pub fn current_lang() -> Lang {
  Lang::from_index(LANG.load(Ordering::Relaxed))
}

/// 在运行时原子切换界面语言
///
/// 多线程并发读取 [`m!`] 时可安全调用，无需加锁。
#[inline]
pub fn set_lang(lang: Lang) {
  LANG.store(lang as usize, Ordering::Relaxed);
}

/// 初始化语言环境
///
/// 根据调试环境变量 `DEBUG_LANG` 或系统区域设置自动选择中英文。
pub fn init_lang() {
  #[cfg(debug_assertions)]
  if let Ok(lang) = std::env::var("DEBUG_LANG") {
    if lang.starts_with("zh") {
      set_lang(Lang::ZhCn);
    } else {
      set_lang(Lang::En);
    }
    return;
  }

  if let Some(lang) = sys_locale::get_locale()
    && lang.starts_with("zh")
  {
    set_lang(Lang::ZhCn);
  }
}

/// 按当前语言取出翻译文案
///
/// - `m!(Key)`：不含占位符的文案，直接查 `I18N_MSG` 表返回 `&'static str`
/// - `m!(Key, 参数...)`：含 `{}` 占位符的文案，走 `format!` 返回 `String`
///
/// 两种形式的返回类型不同，拼接时注意用 `&` 或 `to_string()` 统一。
/// 使用前所在模块必须先调用 [`include_lang!`]，且键名需存在于同名的 `lang/*.yml` 中，
/// 否则会在编译期报错。
#[macro_export]
macro_rules! m {
  ($msg:ident) => {
    I18N_MSG[I18nMsg::$msg as usize][$crate::current_lang() as usize]
  };
  ($msg:ident,) => {
    __i18n_fmt!($msg, $crate::current_lang())
  };
  ($msg:ident, $($arg:expr),+ $(,)?) => {
    __i18n_fmt!($msg, $crate::current_lang(), $($arg),+)
  };
}

/// 引入当前源文件对应的国际化代码
///
/// 由 `build.rs` 依据 `lang/` 下与源文件同名的 `.yml` 生成，
/// 展开后提供 `I18nMsg`、`I18N_MSG` 与 `__i18n_fmt!`，供 [`m!`] 使用；
/// `lang/bin/*.yml` 还会额外引入 `init_lang`。
///
/// 每个使用 [`m!`] 的源文件都需要在顶层调用一次。
#[macro_export]
macro_rules! include_lang {
  () => {
    include!(concat!(env!("OUT_DIR"), "/i18n/", file!()));
  };
}

/// 路径转换扩展，提供绝对路径与相对路径之间的互相转换
///
/// 所有转换结果都会经过 [`path_clean::PathClean::clean`] 规范化。
// `from_absolute` 语义上取的是“基准目录”而非 Rust 约定的 `From` 转换。
#[allow(clippy::wrong_self_convention)]
pub trait PathConvert {
  /// 以 `from` 为基准目录把路径转为绝对路径
  ///
  /// `self` 为绝对路径时原样返回，否则拼接到 `from` 之后。
  fn from_absolute(&self, from: impl AsRef<Path>) -> PathBuf;

  /// 把路径转为绝对路径
  ///
  /// `self` 为绝对路径时原样返回，否则拼接到当前工作目录之后。
  fn to_absolute(&self) -> Result<PathBuf>;

  /// 计算从 `from` 到 `self` 的相对路径
  ///
  /// `self` 不在 `from` 之内时允许通过 `..` 向上跳出。
  fn to_relative(&self, from: impl AsRef<Path>) -> Result<PathBuf>;

  /// 计算从 `from` 到 `self` 的相对路径，并限制结果不能跳出 `from`
  ///
  /// `self` 不在 `from` 之内时返回 `ErrorKind::InvalidInput`。
  fn to_relative_limit(&self, from: impl AsRef<Path>) -> Result<PathBuf>;
}

impl PathConvert for Path {
  fn from_absolute(&self, from: impl AsRef<Path>) -> PathBuf {
    from_absolute(self, from)
  }
  fn to_absolute(&self) -> Result<PathBuf> {
    to_absolute(self)
  }
  fn to_relative(&self, from: impl AsRef<Path>) -> Result<PathBuf> {
    to_relative(from, self, false)
  }
  fn to_relative_limit(&self, from: impl AsRef<Path>) -> Result<PathBuf> {
    to_relative(from, self, true)
  }
}

impl PathConvert for PathBuf {
  fn from_absolute(&self, from: impl AsRef<Path>) -> PathBuf {
    from_absolute(self, from)
  }
  fn to_absolute(&self) -> Result<PathBuf> {
    to_absolute(self)
  }
  fn to_relative(&self, from: impl AsRef<Path>) -> Result<PathBuf> {
    to_relative(from, self, false)
  }
  fn to_relative_limit(&self, from: impl AsRef<Path>) -> Result<PathBuf> {
    to_relative(from, self, true)
  }
}

/// 以 `from` 为基准目录把 `path` 规范化为绝对路径
fn from_absolute(path: impl AsRef<Path>, from: impl AsRef<Path>) -> PathBuf {
  let path = path.as_ref();
  if path.is_absolute() {
    path.to_path_buf()
  } else {
    from.as_ref().join(path)
  }
  .clean()
}

/// 把 `path` 规范化为绝对路径，相对路径相对当前工作目录解析
///
/// 读取当前工作目录失败时返回错误。
fn to_absolute(path: impl AsRef<Path>) -> Result<PathBuf> {
  let path = path.as_ref();
  Ok(
    if path.is_absolute() {
      path.to_path_buf()
    } else {
      std::env::current_dir()?.join(path)
    }
    .clean(),
  )
}

/// 计算从 `from` 到 `to` 的相对路径，两端都会先解析为绝对路径
///
/// 逐组件比较公共前缀；`limit` 为 `true` 时 `to` 必须位于 `from` 之内，
/// 否则返回 `ErrorKind::InvalidInput`；为 `false` 时允许用 `..` 向上跳出。
/// 两端完全相同时返回 `.`。
fn to_relative(from: impl AsRef<Path>, to: impl AsRef<Path>, limit: bool) -> Result<PathBuf> {
  let from = from.as_ref().to_absolute()?;
  let from: Vec<_> = from.components().collect();
  let to = to.as_ref().to_absolute()?;
  let to: Vec<_> = to.components().collect();
  let same = from
    .iter()
    .zip(to.iter())
    .take_while(|(a, b)| a == b)
    .count();
  if limit && same < from.len() {
    return Err(Error::new(ErrorKind::InvalidInput, m!(PathOutOfLimit)));
  }
  let mut path = PathBuf::new();
  for _ in same..from.len() {
    path.push("..");
  }
  for i in &to[same..] {
    path.push(i);
  }
  if path.as_os_str().is_empty() {
    path.push(".");
  }
  Ok(path)
}

/// 生成长度为 `length` 的随机字母数字字符串
///
/// 用作临时目录名、挂载点名等，只保证尽量不重复，不适用于安全相关场景。
pub fn tempname(length: usize) -> String {
  std::iter::repeat_with(fastrand::alphanumeric)
    .take(length)
    .collect()
}

/// 把参数中的 `{}` 替换为 `path`，用于在启动参数里引用应用根目录
///
/// `path` 一般是镜像挂载点（兼容模式下为解压目录），运行前无法预知，
/// 因此打包时可以写出 `cmd /c start {}\start.cmd` 这样的参数。
///
/// 替换规则，只识别下列完整序列，其余内容原样保留：
///
/// | 参数写法 | 结果 |
/// | :--- | :--- |
/// | `{}` | `path` |
/// | `{{}}` | 字面量 `{}` |
/// | `{`、`{a}` 等 | 原样保留 |
///
/// 替换产生的内容不会被再次扫描，因此 `path` 自身含 `{}` 也不会被二次替换。
///
/// 每个参数独立处理，替换后仍是**一个**参数，含空格也不会被拆开。
pub fn format_args<T: AsRef<str>>(args: &[T], path: &Path) -> Vec<String> {
  let path_str = path.to_string_lossy();
  args
    .iter()
    .map(|s| {
      let s = s.as_ref();
      let mut result = String::with_capacity(s.len());
      let mut start = 0;
      while let Some(idx) = s[start..].find('{') {
        let abs_idx = start + idx;
        result.push_str(&s[start..abs_idx]);
        if s[abs_idx..].starts_with("{{}}") {
          result.push_str("{}");
          start = abs_idx + 4;
        } else if s[abs_idx..].starts_with("{}") {
          result.push_str(&path_str);
          start = abs_idx + 2;
        } else {
          result.push('{');
          start = abs_idx + 1;
        }
      }
      result.push_str(&s[start..]);
      result
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 当前工作目录，测试中作为绝对基准路径使用
  fn base() -> PathBuf {
    std::env::current_dir().unwrap().clean()
  }

  #[test]
  fn from_absolute_absolute_path_is_cleaned() {
    let base = base();
    let path = base.join("a").join("..").join("b");
    assert_eq!(path.from_absolute(&base), base.join("b"));
    assert_eq!(base.from_absolute(&base), base);
  }

  #[test]
  fn from_absolute_relative_path_is_joined() {
    let base = base();
    assert_eq!(Path::new("a").from_absolute(&base), base.join("a"));
    assert_eq!(
      Path::new("a/b/c").from_absolute(&base),
      base.join("a").join("b").join("c")
    );
    assert_eq!(Path::new(".").from_absolute(&base), base);
    assert_eq!(
      Path::new("..").from_absolute(&base),
      base.parent().unwrap().to_path_buf()
    );
  }

  #[test]
  fn from_absolute_ignores_base_when_absolute() {
    let base = base();
    let other = base.join("other");
    assert_eq!(base.from_absolute(&other), base);
  }

  #[test]
  fn to_absolute_keeps_absolute_path() {
    let base = base();
    assert_eq!(base.to_absolute().unwrap(), base);
  }

  #[test]
  fn to_absolute_joins_current_dir() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(Path::new("a").to_absolute().unwrap(), cwd.join("a").clean());
    assert_eq!(
      Path::new("a/../b").to_absolute().unwrap(),
      cwd.join("b").clean()
    );
  }

  #[test]
  fn to_relative_same_path_is_current_dir() {
    let base = base();
    assert_eq!(base.to_relative(&base).unwrap(), Path::new("."));
    // 相对路径会被解析到当前工作目录
    assert_eq!(Path::new(".").to_relative(&base).unwrap(), Path::new("."));
  }

  #[test]
  fn to_relative_child_path() {
    let base = base();
    assert_eq!(base.join("a").to_relative(&base).unwrap(), Path::new("a"));
    assert_eq!(
      base.join("a").join("b").to_relative(&base).unwrap(),
      Path::new("a").join("b")
    );
  }

  #[test]
  fn to_relative_parent_path() {
    let base = base();
    assert_eq!(
      base.parent().unwrap().to_relative(&base).unwrap(),
      Path::new("..")
    );
  }

  #[test]
  fn to_relative_sibling_path() {
    let base = base().join("a");
    assert_eq!(
      base.parent().unwrap().join("b").to_relative(&base).unwrap(),
      Path::new("..").join("b")
    );
  }

  #[test]
  fn to_relative_accepts_relative_input() {
    let base = base();
    assert_eq!(
      Path::new("a/b").to_relative(&base).unwrap(),
      Path::new("a").join("b")
    );
  }

  #[test]
  fn to_relative_limit_allows_path_inside_base() {
    let base = base();
    assert_eq!(base.to_relative_limit(&base).unwrap(), Path::new("."));
    assert_eq!(
      base.join("a").to_relative_limit(&base).unwrap(),
      Path::new("a")
    );
    assert_eq!(
      base.join("a/b/c").to_relative_limit(&base).unwrap(),
      Path::new("a").join("b").join("c")
    );
  }

  #[test]
  fn to_relative_limit_rejects_path_outside_base() {
    let base = base().join("a");
    let err = base.parent().unwrap().to_relative_limit(&base).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains(m!(PathOutOfLimit)));
  }

  #[test]
  fn to_relative_distinguishes_prefix_siblings() {
    let base = base();
    // "abc" 与 "abd" 只是字符串前缀相同，不应被当作包含关系
    assert_eq!(
      base.join("abd").to_relative(base.join("abc")).unwrap(),
      Path::new("..").join("abd")
    );
  }

  #[test]
  fn to_relative_limit_rejects_prefix_sibling() {
    let base = base();
    let err = base
      .join("abd")
      .to_relative_limit(base.join("abc"))
      .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
  }

  #[test]
  fn to_relative_limit_allows_without_limit() {
    let base = base().join("a");
    // 与 to_relative_limit 相同的输入，未限制时应当成功
    assert_eq!(
      base.parent().unwrap().to_relative(&base).unwrap(),
      Path::new("..")
    );
  }

  #[test]
  fn path_convert_is_implemented_for_pathbuf() {
    let base = base();
    let buf: PathBuf = base.join("a");
    assert_eq!(buf.to_relative(&base).unwrap(), Path::new("a"));
    assert_eq!(buf.to_relative_limit(&base).unwrap(), Path::new("a"));
    assert_eq!(buf.to_absolute().unwrap(), buf);
    assert_eq!(Path::new("a").from_absolute(&base), buf);
  }

  #[test]
  fn lang_matches_i18n_msg_layout() {
    // Lang 的枚举值即 I18N_MSG 的第二维下标，改动其一必须同步
    assert_eq!(Lang::En as usize, 0);
    assert_eq!(Lang::ZhCn as usize, 1);

    let msg = I18N_MSG[I18nMsg::PathOutOfLimit as usize];
    assert_eq!(msg.len(), 2);
    assert!(!msg[Lang::En as usize].is_empty());
    assert!(!msg[Lang::ZhCn as usize].is_empty());
    assert_ne!(msg[Lang::En as usize], msg[Lang::ZhCn as usize]);
    // 原子切换语言后 m! 应立即返回对应语言，最后恢复默认英文以免干扰并行测试
    set_lang(Lang::ZhCn);
    assert_eq!(m!(PathOutOfLimit), msg[Lang::ZhCn as usize]);
    set_lang(Lang::En);
    assert_eq!(m!(PathOutOfLimit), msg[Lang::En as usize]);
  }

  #[test]
  fn lang_from_index_falls_back_to_en() {
    // 非法下标必须安全回退为英文，避免查表越界
    assert_eq!(Lang::from_index(0), Lang::En);
    assert_eq!(Lang::from_index(1), Lang::ZhCn);
    assert_eq!(Lang::from_index(99), Lang::En);
  }

  #[test]
  fn tempname_length() {
    assert_eq!(tempname(0), "");
    assert_eq!(tempname(1).len(), 1);
    assert_eq!(tempname(6).len(), 6);
    assert_eq!(tempname(64).len(), 64);
  }

  #[test]
  fn tempname_is_alphanumeric() {
    assert!(tempname(128).chars().all(|c| c.is_ascii_alphanumeric()));
  }

  #[test]
  fn tempname_is_not_constant() {
    assert_ne!(tempname(32), tempname(32));
  }

  /// 替换用的应用根目录，取固定值以免受运行环境影响
  const APP: &str = r"C:\app dir";

  /// 用固定的应用根目录替换单个参数，便于逐条对比
  fn fmt(arg: &str) -> String {
    format_args(&[arg], Path::new(APP)).pop().unwrap()
  }

  #[test]
  fn format_args_replaces_placeholder_with_path() {
    assert_eq!(fmt("{}"), APP);
    assert_eq!(fmt(r"{}\start.cmd"), format!(r"{APP}\start.cmd"));
    assert_eq!(fmt("--path={}"), format!("--path={APP}"));
    // 同一个参数里的多个占位符都会被替换
    assert_eq!(fmt("{}{}"), format!("{APP}{APP}"));
    assert_eq!(fmt("a{}b{}c"), format!("a{APP}b{APP}c"));
  }

  #[test]
  fn format_args_keeps_arguments_without_placeholder() {
    for arg in ["", "cmd", "/c", "no_braces", "a b", "--flag=1"] {
      assert_eq!(fmt(arg), arg, "arg = {arg:?}");
    }
  }

  #[test]
  fn format_args_escapes_double_braces() {
    assert_eq!(fmt("{{}}"), "{}");
    assert_eq!(fmt("{{{}}}"), "{{}}");
    assert_eq!(fmt("--fmt={{}}"), "--fmt={}");
    // 转义与替换相邻时互不影响
    assert_eq!(fmt("{{}}{}"), format!("{{}}{APP}"));
    assert_eq!(fmt("{}_{{}}_{}"), format!("{APP}_{{}}_{APP}"));
  }

  #[test]
  fn format_args_keeps_other_braces_literal() {
    // 只识别完整的 `{}` 与 `{{}}`，其余以 `{` 开头的内容原样保留
    for arg in ["{", "{a}", "{abc}{", "}", "}{", "a}b"] {
      assert_eq!(fmt(arg), arg, "arg = {arg:?}");
    }
    // `{{}` 少一个 `}`，不构成转义：前一个 `{` 保留，后面的 `{}` 仍会被替换
    assert_eq!(fmt("{{}"), format!("{{{APP}"));
  }

  #[test]
  fn format_args_does_not_rescan_substituted_path() {
    // 替换结果不再参与扫描，路径自身含 `{}` 也不会被二次替换
    let path = Path::new(r"C:\a{}b");
    assert_eq!(
      format_args(&["{}", r"{}\x"], path),
      [r"C:\a{}b".to_string(), r"C:\a{}b\x".to_string()]
    );
  }

  #[test]
  fn format_args_maps_each_argument_independently() {
    let args = ["cmd", "/c", "start", r"{}\start.cmd"];
    assert_eq!(
      format_args(&args, Path::new(APP)),
      [
        "cmd".to_string(),
        "/c".to_string(),
        "start".to_string(),
        format!(r"{APP}\start.cmd"),
      ]
    );
    // 空参数列表不会产生多余元素
    assert!(format_args::<String>(&[], Path::new(APP)).is_empty());
  }
}
