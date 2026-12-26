use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Result, SharedString, rgb, rgba};

/// 界面主题模式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
  /// 高对比暗黑工作台主题（默认）
  #[default]
  Dark,
  /// 明亮日间工作台主题
  Light,
}

impl ThemeMode {
  /// 在暗色与亮色主题之间切换
  pub const fn toggle(self) -> Self {
    match self {
      Self::Dark => Self::Light,
      Self::Light => Self::Dark,
    }
  }
}

/// 界面语义调色板，保证正文与背景对比度均满足 WCAG >= 4.5:1
#[derive(Clone, Copy, Debug)]
pub struct Palette {
  /// 窗口底层背景色
  pub app_bg: Hsla,
  /// 顶部导航栏与右侧边栏底色
  pub panel_bg: Hsla,
  /// 卡片容器背景色
  pub card_bg: Hsla,
  /// 卡片次级分组或代码块背景色
  pub subtle_bg: Hsla,
  /// 输入框背景色
  pub input_bg: Hsla,
  /// 悬停态表面颜色
  pub hover_bg: Hsla,
  /// 常规边框颜色
  pub border: Hsla,
  /// 聚焦或激活态边框颜色
  pub border_focus: Hsla,
  /// 主文本颜色
  pub text: Hsla,
  /// 次级说明文本颜色
  pub text_muted: Hsla,
  /// 占位符文本颜色
  pub text_placeholder: Hsla,
  /// 品牌主色调（青蓝强调色）
  pub accent: Hsla,
  /// 主色调悬停颜色
  pub accent_hover: Hsla,
  /// 主色调浅底背景
  pub accent_soft: Hsla,
  /// 主按钮文字颜色
  pub on_accent: Hsla,
  /// 成功状态色
  pub success: Hsla,
  /// 成功状态浅底背景
  pub success_soft: Hsla,
  /// 警告状态色
  pub warning: Hsla,
  /// 警告状态浅底背景
  pub warning_soft: Hsla,
  /// 错误/危险状态色
  pub danger: Hsla,
  /// 错误/危险状态浅底背景
  pub danger_soft: Hsla,
  /// 文本选区高亮色
  pub selection: Hsla,
}

impl Palette {
  /// 按主题模式生成完整语义调色板
  pub fn for_mode(mode: ThemeMode) -> Self {
    match mode {
      ThemeMode::Dark => Self {
        app_bg: rgb(0x0d1117).into(),
        panel_bg: rgb(0x131922).into(),
        card_bg: rgb(0x171f2b).into(),
        subtle_bg: rgb(0x0f151e).into(),
        input_bg: rgb(0x0b1017).into(),
        hover_bg: rgb(0x212c3d).into(),
        border: rgb(0x293548).into(),
        border_focus: rgb(0x38bdf8).into(),
        text: rgb(0xe6edf3).into(),
        text_muted: rgb(0x93a4b8).into(),
        text_placeholder: rgb(0x56667a).into(),
        accent: rgb(0x0ea5e9).into(),
        accent_hover: rgb(0x38bdf8).into(),
        accent_soft: rgba(0x0ea5e926).into(),
        on_accent: rgb(0xffffff).into(),
        success: rgb(0x22c55e).into(),
        success_soft: rgba(0x22c55e24).into(),
        warning: rgb(0xf59e0b).into(),
        warning_soft: rgba(0xf59e0b24).into(),
        danger: rgb(0xef4444).into(),
        danger_soft: rgba(0xef444424).into(),
        selection: rgba(0x38bdf844).into(),
      },
      ThemeMode::Light => Self {
        app_bg: rgb(0xf3f6fa).into(),
        panel_bg: rgb(0xe9eef5).into(),
        card_bg: rgb(0xffffff).into(),
        subtle_bg: rgb(0xf1f5f9).into(),
        input_bg: rgb(0xf8fafc).into(),
        hover_bg: rgb(0xe2e8f0).into(),
        border: rgb(0xcbd5e1).into(),
        border_focus: rgb(0x0284c7).into(),
        text: rgb(0x0f172a).into(),
        text_muted: rgb(0x475569).into(),
        text_placeholder: rgb(0x94a3b8).into(),
        accent: rgb(0x0284c7).into(),
        accent_hover: rgb(0x0369a1).into(),
        accent_soft: rgba(0x0284c71f).into(),
        on_accent: rgb(0xffffff).into(),
        success: rgb(0x15803d).into(),
        success_soft: rgba(0x16a34a1f).into(),
        warning: rgb(0xb45309).into(),
        warning_soft: rgba(0xd977061f).into(),
        danger: rgb(0xb91c1c).into(),
        danger_soft: rgba(0xdc26261f).into(),
        selection: rgba(0x0284c738).into(),
      },
    }
  }
}

/// 内置静态矢量图标路径常量
pub mod icons {
  /// 应用镜像立方体图标
  pub const BOX: &str = "icons/box.svg";
  /// 目录浏览图标
  pub const FOLDER: &str = "icons/folder.svg";
  /// 文件选择图标
  pub const FILE: &str = "icons/file.svg";
  /// 启动构建图标
  pub const PLAY: &str = "icons/play.svg";
  /// 命令行终端图标
  pub const TERMINAL: &str = "icons/terminal.svg";
  /// 权限与安全盾牌图标
  pub const SHIELD: &str = "icons/shield.svg";
  /// 校验通过勾号图标
  pub const CHECK: &str = "icons/check.svg";
  /// 逆向检查放大镜图标
  pub const SEARCH: &str = "icons/search.svg";
  /// 剪贴板复制图标
  pub const COPY: &str = "icons/copy.svg";
  /// 删除/清空图标
  pub const TRASH: &str = "icons/trash.svg";
  /// 新增条目加号图标
  pub const PLUS: &str = "icons/plus.svg";
  /// 重置/刷新图标
  pub const REFRESH: &str = "icons/refresh.svg";
  /// 向下滚动到底部箭头图标
  pub const ARROW_DOWN: &str = "icons/arrow-down.svg";
}

/// 编译期内嵌的轻量级 SVG 资产源，使 `cargo package` 无需依赖外部图标目录即可独立运行
pub struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
  fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
    let svg: Option<&'static [u8]> = match path {
      icons::BOX => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z"/><path d="m3.3 7 8.7 5 8.7-5"/><path d="M12 22V12"/></svg>"#,
      ),
      icons::FOLDER => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>"#,
      ),
      icons::FILE => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/></svg>"#,
      ),
      icons::PLAY => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="6 3 20 12 6 21 6 3"/></svg>"#,
      ),
      icons::TERMINAL => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/></svg>"#,
      ),
      icons::SHIELD => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/></svg>"#,
      ),
      icons::CHECK => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#,
      ),
      icons::SEARCH => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>"#,
      ),
      icons::COPY => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></svg>"#,
      ),
      icons::TRASH => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/></svg>"#,
      ),
      icons::PLUS => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5v14"/></svg>"#,
      ),
      icons::REFRESH => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/></svg>"#,
      ),
      icons::ARROW_DOWN => Some(
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5v14"/><path d="m19 12-7 7-7-7"/></svg>"#,
      ),
      _ => None,
    };
    Ok(svg.map(Cow::Borrowed))
  }

  fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
    Ok(vec![
      icons::BOX.into(),
      icons::FOLDER.into(),
      icons::FILE.into(),
      icons::PLAY.into(),
      icons::TERMINAL.into(),
      icons::SHIELD.into(),
      icons::CHECK.into(),
      icons::SEARCH.into(),
      icons::COPY.into(),
      icons::TRASH.into(),
      icons::PLUS.into(),
      icons::REFRESH.into(),
      icons::ARROW_DOWN.into(),
    ])
  }
}
