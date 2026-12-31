#![cfg_attr(not(test), windows_subsystem = "windows")]

#[path = "gui/input.rs"]
mod input;
#[path = "gui/theme.rs"]
mod theme;

use std::{
  io::ErrorKind,
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  time::{Duration, Instant},
};

use gpui::{
  App, Bounds, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle, Focusable, Hsla,
  KeyBinding, PathPromptOptions, ScrollHandle, SharedString, Subscription, Task, TitlebarOptions,
  Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, size, svg,
};
use gpui_platform::application;
use input::{InputChanged, InputSubmitted, TextInput, bind_input_keys};
use theme::{EmbeddedAssets, Palette, ThemeMode, icons};
use win_appimg::{
  current_lang, format_args, include_lang,
  pack::{
    ArtifactInspection, CliShell, DEFAULT_COMPRESS_LEVEL, DetectedCarrier,
    MKDWARFS_DEFAULT_COMPRESS_LEVEL, MKDWARFS_LZMA_WARN_LEVEL, MKDWARFS_MAX_COMPRESS_LEVEL,
    MKDWARFS_MIN_COMPRESS_LEVEL, PackEvent, PackLogKind, PackOptions, PackReport, PackStage,
    PayloadCarrier, SUBSYSTEM_WINDOWS_CUI, SourceKind, SourceSummary, cancelled_error,
    compress_level_bounds, detect_default_carrier, ensure_exe_extension, format_cli_command,
    has_mkdwarfs_in_path, inspect_artifact, pack_with_carrier, parse_version_segments,
    scan_source_summary, split_command_line,
  },
  payload::{WritableType, show_length},
  set_lang,
};

include_lang!();

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

actions!(
  win_appimg_gui,
  [StartBuildShortcut, CancelBuildShortcut, QuitApp]
);

/// 常用的 Windows PE 版本信息预设键，方便一键添加
const COMMON_VERSION_KEYS: &[(&str, &str)] = &[
  ("ProductName", "MyApp"),
  ("FileVersion", "1.0.0.0"),
  ("ProductVersion", "1.0.0.0"),
  ("FileDescription", ""),
  ("CompanyName", ""),
  ("LegalCopyright", ""),
  ("OriginalFilename", ""),
];

/// 主界面顶部工作区标签页
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WorkspaceTab {
  /// 应用镜像打包构建器
  #[default]
  Builder,
  /// 已打包 `.exe` / `.dwarfs` 产物检查器
  Inspector,
}

/// 单条构建日志记录，支持多行自动折行与实时滚动展示
#[derive(Clone, Debug)]
struct GuiLogLine {
  /// 前缀符号（`=>` / `-->` / `!->` / `ERR`）
  prefix: &'static str,
  /// 日志正文
  text: SharedString,
  /// 语义色彩分类
  tone: LogTone,
}

/// 日志行的颜色类别
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogTone {
  Stage,
  Step,
  Warning,
  Success,
  Error,
}

/// 后台打包线程与前台 GPUI 渲染循环之间的共享遥测缓冲
struct BuildSharedTelemetry {
  /// 待前台批量消费的日志与阶段事件队列
  pending_events: Vec<PackEvent>,
  /// 最新单条目扫描进度（高频覆盖，避免每文件入队造成锁竞争）
  latest_entry: Option<(u64, u64, u64, String)>,
  /// 打包最终结果（`Some` 表示后台任务已结束）
  outcome: Option<std::io::Result<PackReport>>,
}

/// 当前构建任务的运行态状态机
#[derive(Clone, Debug, Default)]
enum BuildRunState {
  /// 尚未执行打包
  #[default]
  Idle,
  /// 正在后台打包
  Running {
    stage: PackStage,
    files_done: u64,
    dirs_done: u64,
    bytes_done: u64,
    current_target: String,
    started_at: Instant,
  },
  /// 打包成功完成
  Succeeded {
    report: PackReport,
    elapsed_secs: f64,
  },
  /// 用户主动取消打包
  Cancelled,
  /// 打包过程中发生错误
  Failed(String),
}

/// 表单静态预检结果（将阻塞错误与可继续的非阻塞告警分离）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PreflightValidation {
  /// 阻止点击“开始构建”的必填或路径错误
  errors: Vec<String>,
  /// 与 CLI `!->` 对齐的可移植性或覆盖关系提示
  warnings: Vec<String>,
}

/// 单行 `--set-info KEY=VALUE` 输入对
struct VersionInfoFieldRow {
  /// 唯一行号，用于稳定绑定 GPUI 元素 ID
  id: u64,
  /// 键名输入框（如 `FileVersion`）
  key: Entity<TextInput>,
  /// 字段值输入框（如 `1.2.3.0`）
  value: Entity<TextInput>,
}

/// 单个固定启动参数输入行
struct ArgFieldRow {
  /// 唯一行号，用于稳定绑定 GPUI 元素 ID
  id: u64,
  /// 参数内容输入框
  input: Entity<TextInput>,
}

/// WinAppImg 跨平台 GPU 加速主视图实体
struct WinAppImgGui {
  focus_handle: FocusHandle,
  theme: ThemeMode,
  tab: WorkspaceTab,
  next_row_id: u64,

  // 载体检测与可选外部载体覆盖
  detected_carrier: DetectedCarrier,
  override_carrier: bool,
  carrier_launcher_input: Entity<TextInput>,
  carrier_depend_input: Entity<TextInput>,

  // 1. 源与输出
  source_input: Entity<TextInput>,
  output_input: Entity<TextInput>,
  source_scanning: bool,
  source_summary: Option<SourceSummary>,
  _source_scan_task: Option<Task<()>>,
  source_scan_seq: u64,

  // 2. 启动与运行参数
  cmd_exe_input: Entity<TextInput>,
  arg_rows: Vec<ArgFieldRow>,
  quick_split_input: Entity<TextInput>,
  workdir_input: Entity<TextInput>,
  started_time_input: Entity<TextInput>,
  external: bool,
  show_console: bool,
  no_depend: bool,
  single_instance: bool,

  // 3. 镜像压缩与可写层
  compress_level: i32,
  use_mkdwarfs: bool,
  mkdwarfs_available: bool,
  writable: WritableType,

  // 4. PE 资源与清单
  req_admin: bool,
  copy_info: bool,
  copy_icon: bool,
  set_icon_input: Entity<TextInput>,
  set_manifest_input: Entity<TextInput>,
  info_rows: Vec<VersionInfoFieldRow>,

  // 右侧等效 CLI、构建遥测与实时日志滚动句柄
  cli_shell: CliShell,
  toast_message: Option<SharedString>,
  _toast_task: Option<Task<()>>,
  build_state: BuildRunState,
  cancel_flag: Option<Arc<AtomicBool>>,
  _build_poll_task: Option<Task<()>>,
  logs: Vec<GuiLogLine>,
  sidebar_scroll: ScrollHandle,
  log_scroll: ScrollHandle,

  // 产物逆向检查器页签
  inspector_input: Entity<TextInput>,
  inspector_scanning: bool,
  inspector_result: Option<std::io::Result<ArtifactInspection>>,
  _inspector_task: Option<Task<()>>,

  // 订阅句柄集合，随视图生命周期自动清理
  _subscriptions: Vec<Subscription>,
}

impl Focusable for WinAppImgGui {
  fn focus_handle(&self, _: &App) -> FocusHandle {
    self.focus_handle.clone()
  }
}

impl WinAppImgGui {
  /// 初始化完整 GUI 视图与所有受控输入组件
  fn new(cx: &mut Context<Self>) -> Self {
    let theme = ThemeMode::Dark;
    let detected_carrier = detect_default_carrier();
    let (init_launcher, init_depend, need_override) = match &detected_carrier {
      DetectedCarrier::EmbeddedInSelf(_) => (String::new(), String::new(), false),
      DetectedCarrier::StandaloneFiles { launcher, depend } => (
        launcher.to_string_lossy().to_string(),
        depend
          .as_ref()
          .map(|p| p.to_string_lossy().to_string())
          .unwrap_or_default(),
        false,
      ),
      DetectedCarrier::Missing => (String::new(), String::new(), true),
    };

    let source_input = cx.new(|cx| TextInput::new(cx, "", m!(SourcePlaceholder), theme));
    let output_input = cx.new(|cx| TextInput::new(cx, "", m!(OutputPlaceholder), theme));
    let cmd_exe_input = cx.new(|cx| TextInput::new(cx, "", m!(CmdExePlaceholder), theme));
    let quick_split_input = cx.new(|cx| TextInput::new(cx, "", m!(QuickSplitPlaceholder), theme));
    let workdir_input = cx.new(|cx| TextInput::new(cx, "", m!(WorkdirPlaceholder), theme));
    let started_time_input = cx.new(|cx| TextInput::new(cx, "0", "0", theme));
    let set_icon_input = cx.new(|cx| TextInput::new(cx, "", m!(SetIconPlaceholder), theme));
    let set_manifest_input = cx.new(|cx| TextInput::new(cx, "", m!(SetManifestPlaceholder), theme));
    let carrier_launcher_input =
      cx.new(|cx| TextInput::new(cx, init_launcher, "launcher.exe", theme));
    let carrier_depend_input = cx.new(|cx| TextInput::new(cx, init_depend, "depend.dwarfs", theme));
    let inspector_input = cx.new(|cx| TextInput::new(cx, "", m!(InspectorPlaceholder), theme));

    let mut subs = Vec::new();
    // 源路径变动时触发异步防抖扫描，自动发现目录统计与候选启动程序
    subs.push(
      cx.subscribe(&source_input, |this: &mut Self, _, _: &InputChanged, cx| {
        this.schedule_source_scan(cx);
      }),
    );
    // 在快速命令行拆分框按回车时立即拆分填入
    subs.push(cx.subscribe(
      &quick_split_input,
      |this: &mut Self, _, _: &InputSubmitted, cx| {
        this.apply_quick_split(cx);
      },
    ));
    // 在产物检查框按回车时立即执行解析
    subs.push(cx.subscribe(
      &inspector_input,
      |this: &mut Self, _, _: &InputSubmitted, cx| {
        this.trigger_inspect(cx);
      },
    ));
    // 其余输入变动时刷新界面使实时 CLI 命令与预检清单即时同步
    for entity in [
      &output_input,
      &cmd_exe_input,
      &workdir_input,
      &started_time_input,
      &set_icon_input,
      &set_manifest_input,
      &carrier_launcher_input,
      &carrier_depend_input,
    ] {
      subs.push(cx.subscribe(entity, |_, _, _: &InputChanged, cx| {
        cx.notify();
      }));
    }

    Self {
      focus_handle: cx.focus_handle(),
      theme,
      tab: WorkspaceTab::Builder,
      next_row_id: 1,
      detected_carrier,
      override_carrier: need_override,
      carrier_launcher_input,
      carrier_depend_input,
      source_input,
      output_input,
      source_scanning: false,
      source_summary: None,
      _source_scan_task: None,
      source_scan_seq: 0,
      cmd_exe_input,
      arg_rows: Vec::new(),
      quick_split_input,
      workdir_input,
      started_time_input,
      external: false,
      show_console: false,
      no_depend: false,
      single_instance: false,
      compress_level: DEFAULT_COMPRESS_LEVEL,
      use_mkdwarfs: false,
      mkdwarfs_available: has_mkdwarfs_in_path(),
      writable: WritableType::None,
      req_admin: false,
      copy_info: false,
      copy_icon: false,
      set_icon_input,
      set_manifest_input,
      info_rows: Vec::new(),
      cli_shell: CliShell::default(),
      toast_message: None,
      _toast_task: None,
      build_state: BuildRunState::Idle,
      cancel_flag: None,
      _build_poll_task: None,
      logs: Vec::new(),
      sidebar_scroll: ScrollHandle::new(),
      log_scroll: ScrollHandle::new(),
      inspector_input,
      inspector_scanning: false,
      inspector_result: None,
      _inspector_task: None,
      _subscriptions: subs,
    }
  }

  /// 是否正处于后台打包执行中
  fn is_building(&self) -> bool {
    matches!(self.build_state, BuildRunState::Running { .. })
  }

  /// 同步所有输入框的主题与可用状态
  fn sync_inputs_state(&mut self, cx: &mut Context<Self>) {
    let disabled = self.is_building();
    let theme = self.theme;
    for input in [
      &self.source_input,
      &self.output_input,
      &self.cmd_exe_input,
      &self.quick_split_input,
      &self.workdir_input,
      &self.started_time_input,
      &self.set_icon_input,
      &self.set_manifest_input,
      &self.carrier_launcher_input,
      &self.carrier_depend_input,
    ] {
      input.update(cx, |it, cx| {
        it.set_theme(theme, cx);
        it.set_disabled(disabled, cx);
      });
    }
    for row in &self.arg_rows {
      row.input.update(cx, |it, cx| {
        it.set_theme(theme, cx);
        it.set_disabled(disabled, cx);
      });
    }
    for row in &self.info_rows {
      row.key.update(cx, |it, cx| {
        it.set_theme(theme, cx);
        it.set_disabled(disabled, cx);
      });
      row.value.update(cx, |it, cx| {
        it.set_theme(theme, cx);
        it.set_disabled(disabled, cx);
      });
    }
    self.inspector_input.update(cx, |it, cx| {
      it.set_theme(theme, cx);
    });
  }

  /// 切换中英文语言并即时刷新窗口标题与所有输入框占位提示文案
  fn toggle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    let next = match current_lang() {
      Lang::En => Lang::ZhCn,
      Lang::ZhCn => Lang::En,
    };
    set_lang(next);
    window.set_window_title(&m!(AppWindowTitle, env!("CARGO_PKG_VERSION")));

    self
      .source_input
      .update(cx, |it, cx| it.set_placeholder(m!(SourcePlaceholder), cx));
    self
      .output_input
      .update(cx, |it, cx| it.set_placeholder(m!(OutputPlaceholder), cx));
    self
      .cmd_exe_input
      .update(cx, |it, cx| it.set_placeholder(m!(CmdExePlaceholder), cx));
    self.quick_split_input.update(cx, |it, cx| {
      it.set_placeholder(m!(QuickSplitPlaceholder), cx)
    });
    self
      .workdir_input
      .update(cx, |it, cx| it.set_placeholder(m!(WorkdirPlaceholder), cx));
    self
      .set_icon_input
      .update(cx, |it, cx| it.set_placeholder(m!(SetIconPlaceholder), cx));
    self.set_manifest_input.update(cx, |it, cx| {
      it.set_placeholder(m!(SetManifestPlaceholder), cx)
    });
    self.inspector_input.update(cx, |it, cx| {
      it.set_placeholder(m!(InspectorPlaceholder), cx)
    });
    for (idx, row) in self.arg_rows.iter().enumerate() {
      let ph = m!(ArgItemPlaceholder, idx + 1);
      row.input.update(cx, |it, cx| it.set_placeholder(ph, cx));
    }
    for row in &self.info_rows {
      row
        .key
        .update(cx, |it, cx| it.set_placeholder(m!(InfoKeyPlaceholder), cx));
      row
        .value
        .update(cx, |it, cx| it.set_placeholder(m!(InfoValPlaceholder), cx));
    }
    cx.notify();
  }

  /// 切换亮色 / 暗色主题
  fn toggle_theme(&mut self, cx: &mut Context<Self>) {
    self.theme = self.theme.toggle();
    self.sync_inputs_state(cx);
    cx.notify();
  }

  /// 重置全部打包配置为默认值
  fn reset_form(&mut self, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    for input in [
      &self.source_input,
      &self.output_input,
      &self.cmd_exe_input,
      &self.quick_split_input,
      &self.workdir_input,
      &self.set_icon_input,
      &self.set_manifest_input,
    ] {
      input.update(cx, |it, cx| it.set_text("", cx));
    }
    self
      .started_time_input
      .update(cx, |it, cx| it.set_text("0", cx));
    self.arg_rows.clear();
    self.info_rows.clear();
    self.external = false;
    self.show_console = false;
    self.no_depend = false;
    self.single_instance = false;
    self.compress_level = DEFAULT_COMPRESS_LEVEL;
    self.use_mkdwarfs = false;
    self.writable = WritableType::None;
    self.req_admin = false;
    self.copy_info = false;
    self.copy_icon = false;
    self.source_summary = None;
    self.source_scanning = false;
    self.build_state = BuildRunState::Idle;
    cx.notify();
  }

  /// 显示短暂操作反馈提示条（2.4 秒后自动消隐）
  fn show_toast(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
    self.toast_message = Some(text.into());
    let executor = cx.background_executor().clone();
    self._toast_task = Some(cx.spawn(async move |this, cx| {
      executor.timer(Duration::from_millis(2400)).await;
      let _ = this.update(cx, |this, cx| {
        this.toast_message = None;
        cx.notify();
      });
    }));
    cx.notify();
  }

  /// 新增一行固定启动参数输入框
  fn add_arg_row(&mut self, initial: impl Into<String>, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    let id = self.next_row_id;
    self.next_row_id += 1;
    let idx = self.arg_rows.len() + 1;
    let theme = self.theme;
    let ph = m!(ArgItemPlaceholder, idx);
    let entity = cx.new(|cx| TextInput::new(cx, initial, ph, theme));
    self
      ._subscriptions
      .push(cx.subscribe(&entity, |_, _, _: &InputChanged, cx| {
        cx.notify();
      }));
    self.arg_rows.push(ArgFieldRow { id, input: entity });
    cx.notify();
  }

  /// 删除指定索引的固定启动参数
  fn remove_arg_row(&mut self, index: usize, cx: &mut Context<Self>) {
    if self.is_building() || index >= self.arg_rows.len() {
      return;
    }
    self.arg_rows.remove(index);
    for (idx, row) in self.arg_rows.iter().enumerate() {
      let ph = m!(ArgItemPlaceholder, idx + 1);
      row.input.update(cx, |it, cx| it.set_placeholder(ph, cx));
    }
    cx.notify();
  }

  /// 将“快速粘贴命令行”输入框中的整串命令按引号词法拆分为 `<COMMAND>` 与独立 `[ARGS...]`
  fn apply_quick_split(&mut self, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    let raw = self.quick_split_input.read(cx).trimmed().to_string();
    let tokens = split_command_line(&raw);
    let Some((first, rest)) = tokens.split_first() else {
      return;
    };
    let first = first.clone();
    let rest = rest.to_vec();
    self
      .cmd_exe_input
      .update(cx, |it, cx| it.set_text(first, cx));
    self.arg_rows.clear();
    for arg in rest {
      self.add_arg_row(arg, cx);
    }
    self
      .quick_split_input
      .update(cx, |it, cx| it.set_text("", cx));
    cx.notify();
  }

  /// 新增或更新一条 `--set-info KEY=VALUE` 版本信息行
  fn add_or_focus_info_row(
    &mut self,
    key_init: impl Into<String>,
    val_init: impl Into<String>,
    cx: &mut Context<Self>,
  ) {
    if self.is_building() {
      return;
    }
    let key_str = key_init.into();
    let val_str = val_init.into();
    // 若点击了预设键芯片且该键已存在，则不重复插入空行
    if !key_str.is_empty()
      && self
        .info_rows
        .iter()
        .any(|r| r.key.read(cx).trimmed() == key_str)
    {
      return;
    }

    let id = self.next_row_id;
    self.next_row_id += 1;
    let theme = self.theme;
    let key_entity = cx.new(|cx| TextInput::new(cx, key_str, m!(InfoKeyPlaceholder), theme));
    let val_entity = cx.new(|cx| TextInput::new(cx, val_str, m!(InfoValPlaceholder), theme));
    self
      ._subscriptions
      .push(cx.subscribe(&key_entity, |_, _, _: &InputChanged, cx| {
        cx.notify();
      }));
    self
      ._subscriptions
      .push(cx.subscribe(&val_entity, |_, _, _: &InputChanged, cx| {
        cx.notify();
      }));
    self.info_rows.push(VersionInfoFieldRow {
      id,
      key: key_entity,
      value: val_entity,
    });
    cx.notify();
  }

  /// 删除指定索引的 `--set-info` 行
  fn remove_info_row(&mut self, index: usize, cx: &mut Context<Self>) {
    if self.is_building() || index >= self.info_rows.len() {
      return;
    }
    self.info_rows.remove(index);
    cx.notify();
  }

  /// 根据源路径在后台线程池中异步扫描文件数、总大小与候选 `.exe` 列表（带 120ms 输入防抖）
  fn schedule_source_scan(&mut self, cx: &mut Context<Self>) {
    self.source_scan_seq = self.source_scan_seq.wrapping_add(1);
    let seq = self.source_scan_seq;
    let raw = self.source_input.read(cx).trimmed().to_string();
    if raw.is_empty() {
      self.source_scanning = false;
      self.source_summary = None;
      self._source_scan_task = None;
      cx.notify();
      return;
    }

    // 输出路径尚为空时自动依据源名称生成合理的默认输出路径
    if self.output_input.read(cx).trimmed().is_empty()
      && let Some(suggested) = suggest_output_from_source(Path::new(&raw))
    {
      self
        .output_input
        .update(cx, |it, cx| it.set_text(suggested, cx));
    }

    let path = PathBuf::from(raw);
    self.source_scanning = true;
    let bg = cx.background_executor().clone();
    self._source_scan_task = Some(cx.spawn(async move |this, cx| {
      bg.timer(Duration::from_millis(120)).await;
      let path_for_scan = path.clone();
      let summary = bg
        .spawn(async move { scan_source_summary(&path_for_scan).ok() })
        .await;
      let _ = this.update(cx, |this, cx| {
        if this.source_scan_seq != seq {
          return;
        }
        this.source_scanning = false;
        // 若启动命令尚为空且扫描到了首选可执行程序，自动填入首个候选
        if this.cmd_exe_input.read(cx).trimmed().is_empty()
          && let Some(first_exe) = summary
            .as_ref()
            .and_then(|s| s.candidate_executables.first())
            .cloned()
        {
          this
            .cmd_exe_input
            .update(cx, |it, cx| it.set_text(first_exe, cx));
        }
        this.source_summary = summary;
        cx.notify();
      });
    }));
    cx.notify();
  }

  /// 处理从操作系统资源管理器 / Finder 拖入窗口的外部文件或目录路径
  fn handle_external_drop(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
    let Some(first) = paths.paths().first() else {
      return;
    };

    if self.tab == WorkspaceTab::Inspector {
      let s = first.to_string_lossy().to_string();
      self.inspector_input.update(cx, |it, cx| it.set_text(s, cx));
      self.trigger_inspect(cx);
      return;
    }

    if self.is_building() {
      return;
    }

    let ext = first
      .extension()
      .and_then(|e| e.to_str())
      .unwrap_or("")
      .to_ascii_lowercase();

    if ext == "ico" {
      let s = first.to_string_lossy().to_string();
      self.set_icon_input.update(cx, |it, cx| it.set_text(s, cx));
      return;
    }
    if ext == "xml" || ext == "manifest" {
      let s = first.to_string_lossy().to_string();
      self
        .set_manifest_input
        .update(cx, |it, cx| it.set_text(s, cx));
      return;
    }

    // 若已选好源目录，拖入其内部的 .exe/.cmd/.bat 时自动换算为镜像内相对启动命令
    let cur_source = self.source_input.read(cx).trimmed().to_string();
    if !cur_source.is_empty() && first.is_file() && matches!(ext.as_str(), "exe" | "cmd" | "bat") {
      let src_path = Path::new(&cur_source);
      if src_path.is_dir()
        && let Ok(rel) = first.strip_prefix(src_path)
      {
        let rel_win = rel
          .components()
          .map(|c| c.as_os_str().to_string_lossy().into_owned())
          .collect::<Vec<_>>()
          .join(r"\");
        self
          .cmd_exe_input
          .update(cx, |it, cx| it.set_text(rel_win, cx));
        return;
      }
    }

    // 若拖入的是已打包好的 WinAppImg .exe，自动切换到检查器打开
    if first.is_file()
      && ext == "exe"
      && matches!(
        inspect_artifact(first),
        Ok(ArtifactInspection::PackagedExe { .. })
      )
    {
      let s = first.to_string_lossy().to_string();
      self.tab = WorkspaceTab::Inspector;
      self.inspector_input.update(cx, |it, cx| it.set_text(s, cx));
      self.trigger_inspect(cx);
      return;
    }

    // 其余情况（目录或 .dwarfs 镜像）作为 <SOURCE> 填入
    let s = first.to_string_lossy().to_string();
    self.source_input.update(cx, |it, cx| it.set_text(s, cx));
  }

  /// 调用原生平台路径选择器并把选中结果填入目标 `TextInput`
  fn browse_existing_path(
    &mut self,
    target: Entity<TextInput>,
    files: bool,
    directories: bool,
    after_pick: Option<fn(&mut Self, &mut Context<Self>)>,
    cx: &mut Context<Self>,
  ) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
      files,
      directories,
      multiple: false,
      prompt: None,
    });
    cx.spawn(async move |this, cx| {
      if let Ok(Ok(Some(mut paths))) = rx.await
        && let Some(chosen) = paths.pop()
      {
        let text = chosen.to_string_lossy().to_string();
        let _ = this.update(cx, |this, cx| {
          target.update(cx, |it, cx| it.set_text(text, cx));
          if let Some(cb) = after_pick {
            cb(this, cx);
          }
          cx.notify();
        });
      }
    })
    .detach();
  }

  /// 调用原生平台“另存为”对话框选择输出 `.exe` 文件路径
  fn browse_output_save_path(&mut self, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    let current_out = self.output_input.read(cx).trimmed().to_string();
    let current_src = self.source_input.read(cx).trimmed().to_string();

    let (base_dir, suggested_name) = resolve_save_dialog_defaults(&current_out, &current_src);
    let rx = cx.prompt_for_new_path(&base_dir, Some(&suggested_name));
    let output_input = self.output_input.clone();
    cx.spawn(async move |this, cx| {
      if let Ok(Ok(Some(chosen))) = rx.await {
        let normalized = ensure_exe_extension(chosen).to_string_lossy().to_string();
        let _ = this.update(cx, |_, cx| {
          output_input.update(cx, |it, cx| it.set_text(normalized, cx));
          cx.notify();
        });
      }
    })
    .detach();
  }

  /// 从当前界面所有控件收集完整的 [`PackOptions`]（与 CLI 参数 100% 映射）
  fn collect_pack_options(&self, cx: &App) -> std::result::Result<PackOptions, String> {
    let started_raw = self.started_time_input.read(cx).trimmed();
    let started_time = if started_raw.is_empty() {
      0u16
    } else {
      started_raw
        .parse::<u16>()
        .map_err(|_| m!(ErrBadStartedTime).to_string())?
    };

    let mut command = Vec::new();
    let cmd_exe = self.cmd_exe_input.read(cx).trimmed();
    if !cmd_exe.is_empty() {
      command.push(cmd_exe.to_string());
      for row in &self.arg_rows {
        // 参数内容原样保留（不 trim 内部空格；完全空白的新行跳过或按用户显式填写保留非空串）
        let val = row.input.read(cx).text();
        if !val.is_empty() {
          command.push(val.to_string());
        }
      }
    }

    let workdir_str = self.workdir_input.read(cx).trimmed();
    let workdir = (!workdir_str.is_empty()).then(|| PathBuf::from(workdir_str));

    let icon_str = self.set_icon_input.read(cx).trimmed();
    let set_icon = (!icon_str.is_empty()).then(|| PathBuf::from(icon_str));

    let manifest_str = self.set_manifest_input.read(cx).trimmed();
    let set_manifest = (!manifest_str.is_empty()).then(|| PathBuf::from(manifest_str));

    let mut set_info = Vec::new();
    for row in &self.info_rows {
      let k = row.key.read(cx).trimmed();
      let v = row.value.read(cx).text();
      if k.is_empty() && v.is_empty() {
        continue;
      }
      set_info.push((k.to_string(), v.to_string()));
    }

    Ok(PackOptions {
      source: PathBuf::from(self.source_input.read(cx).trimmed()),
      output: PathBuf::from(self.output_input.read(cx).trimmed()),
      command,
      workdir,
      compress_level: self.compress_level,
      external: self.external,
      no_depend: self.no_depend,
      show_console: self.show_console,
      req_admin: self.req_admin,
      single_instance: self.single_instance,
      copy_info: self.copy_info,
      copy_icon: self.copy_icon,
      set_info,
      set_icon,
      set_manifest,
      use_mkdwarfs: self.use_mkdwarfs,
      started_time,
      writable: self.writable,
    })
  }

  /// 解析当前选定的 [`PayloadCarrier`]
  fn resolve_carrier(&self, cx: &App) -> Option<PayloadCarrier> {
    if !self.override_carrier {
      match &self.detected_carrier {
        DetectedCarrier::EmbeddedInSelf(_) => return Some(PayloadCarrier::CurrentExe),
        DetectedCarrier::StandaloneFiles { launcher, depend } => {
          if launcher.is_file() && (self.no_depend || depend.as_ref().is_some_and(|d| d.is_file()))
          {
            return Some(PayloadCarrier::Standalone {
              launcher: launcher.clone(),
              depend: depend.clone(),
            });
          }
        }
        DetectedCarrier::Missing => {}
      }
    }

    let launcher_raw = self.carrier_launcher_input.read(cx).trimmed();
    if launcher_raw.is_empty() {
      return None;
    }
    let launcher = PathBuf::from(launcher_raw);
    if !launcher.is_file() {
      return None;
    }
    let depend_raw = self.carrier_depend_input.read(cx).trimmed();
    let depend = (!depend_raw.is_empty()).then(|| PathBuf::from(depend_raw));
    if !self.no_depend && !depend.as_ref().is_some_and(|p| p.is_file()) {
      return None;
    }
    Some(PayloadCarrier::Standalone { launcher, depend })
  }

  /// 执行构建前全量静态校验，汇总阻塞性错误与非阻塞告警
  fn validate_preflight(&self, cx: &App) -> PreflightValidation {
    let opts = match self.collect_pack_options(cx) {
      Ok(opts) => opts,
      Err(err) => {
        return PreflightValidation {
          errors: vec![err],
          warnings: Vec::new(),
        };
      }
    };
    let carrier_ok = self.resolve_carrier(cx).is_some();
    evaluate_preflight(&opts, carrier_ok)
  }

  /// 启动异步后台打包流水线，所有重度 I/O 与 ZSTD 压缩均在 `background_executor` 执行，零阻塞 UI 帧率
  fn start_build(&mut self, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    let validation = self.validate_preflight(cx);
    if !validation.errors.is_empty() {
      return;
    }
    let Ok(options) = self.collect_pack_options(cx) else {
      return;
    };
    let Some(carrier) = self.resolve_carrier(cx) else {
      return;
    };

    #[cfg(debug_assertions)]
    println!("启动 GUI 打包任务: {options:?}");

    self.logs.clear();
    self.log_scroll.scroll_to_bottom();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    self.cancel_flag = Some(cancel_flag.clone());

    let shared = Arc::new(Mutex::new(BuildSharedTelemetry {
      pending_events: Vec::with_capacity(32),
      latest_entry: None,
      outcome: None,
    }));

    let started_at = Instant::now();
    self.build_state = BuildRunState::Running {
      stage: PackStage::BuildImage,
      files_done: 0,
      dirs_done: 0,
      bytes_done: 0,
      current_target: String::new(),
      started_at,
    };
    self.sync_inputs_state(cx);

    let bg = cx.background_executor().clone();
    let shared_for_worker = shared.clone();
    let cancel_for_worker = cancel_flag;
    bg.spawn(async move {
      let mut last_entry_flush = Instant::now();
      let mut pending_entry: Option<(u64, u64, u64, String)> = None;

      let result = pack_with_carrier(&options, &carrier, &mut |event| {
        if cancel_for_worker.load(Ordering::Relaxed) {
          return Err(cancelled_error());
        }
        match event {
          PackEvent::Entry {
            files_done,
            dirs_done,
            bytes_done,
            target,
          } => {
            // 每 12ms 向共享状态刷写一次最新文件计数，避免十万小文件场景频繁争用互斥锁
            if last_entry_flush.elapsed() >= Duration::from_millis(12) {
              if let Ok(mut guard) = shared_for_worker.lock() {
                guard.latest_entry = Some((files_done, dirs_done, bytes_done, target));
              }
              pending_entry = None;
              last_entry_flush = Instant::now();
            } else {
              pending_entry = Some((files_done, dirs_done, bytes_done, target));
            }
          }
          other => {
            if let Ok(mut guard) = shared_for_worker.lock() {
              if let Some(entry) = pending_entry.take() {
                guard.latest_entry = Some(entry);
              }
              guard.pending_events.push(other);
            }
          }
        }
        Ok(())
      });

      if let Ok(mut guard) = shared_for_worker.lock() {
        if let Some(entry) = pending_entry.take() {
          guard.latest_entry = Some(entry);
        }
        guard.outcome = Some(result);
      }
    })
    .detach();

    // 前台以 ~40 FPS 节拍批量拉取后台遥测并触发重绘，构建结束立即退出轮询
    let poll_bg = cx.background_executor().clone();
    self._build_poll_task = Some(cx.spawn(async move |this, cx| {
      loop {
        poll_bg.timer(Duration::from_millis(24)).await;
        let (events, latest_entry, outcome) = {
          let Ok(mut guard) = shared.lock() else {
            break;
          };
          (
            std::mem::take(&mut guard.pending_events),
            guard.latest_entry.take(),
            guard.outcome.take(),
          )
        };

        let finished = outcome.is_some();
        let update_ok = this.update(cx, |this, cx| {
          this.consume_telemetry_batch(events, latest_entry, outcome, started_at, cx);
        });
        if finished || update_ok.is_err() {
          break;
        }
      }
    }));

    cx.notify();
  }

  /// 批量消费后台打包产生的阶段、进度与日志，并在结束时解锁表单
  fn consume_telemetry_batch(
    &mut self,
    events: Vec<PackEvent>,
    latest_entry: Option<(u64, u64, u64, String)>,
    outcome: Option<std::io::Result<PackReport>>,
    started_at: Instant,
    cx: &mut Context<Self>,
  ) {
    let mut changed = false;
    let mut logs_updated = false;
    if let Some((files, dirs, bytes, target)) = latest_entry
      && let BuildRunState::Running {
        files_done,
        dirs_done,
        bytes_done,
        current_target,
        ..
      } = &mut self.build_state
    {
      *files_done = files;
      *dirs_done = dirs;
      *bytes_done = bytes;
      *current_target = target;
      changed = true;
    }

    for ev in events {
      changed = true;
      match ev {
        PackEvent::Stage(new_stage) => {
          if let BuildRunState::Running { stage, .. } = &mut self.build_state {
            *stage = new_stage;
          }
        }
        PackEvent::Log { kind, message } => {
          let tone = match kind {
            PackLogKind::Stage => LogTone::Stage,
            PackLogKind::Step => LogTone::Step,
            PackLogKind::Warning => LogTone::Warning,
          };
          self.logs.push(GuiLogLine {
            prefix: kind.cli_prefix(),
            text: message.into(),
            tone,
          });
          logs_updated = true;
        }
        PackEvent::Entry { .. } => {}
      }
    }

    if let Some(res) = outcome {
      changed = true;
      logs_updated = true;
      self.cancel_flag = None;
      match res {
        Ok(report) => {
          if let Some(last) = self.logs.last_mut() {
            last.tone = LogTone::Success;
          }
          self.build_state = BuildRunState::Succeeded {
            report,
            elapsed_secs: started_at.elapsed().as_secs_f64(),
          };
        }
        Err(err) if err.kind() == ErrorKind::Interrupted => {
          self.logs.push(GuiLogLine {
            prefix: "!->",
            text: err.to_string().into(),
            tone: LogTone::Warning,
          });
          self.build_state = BuildRunState::Cancelled;
        }
        Err(err) => {
          let msg = err.to_string();
          #[cfg(debug_assertions)]
          eprintln!("GUI 打包失败: {err:?}");
          self.logs.push(GuiLogLine {
            prefix: "ERR",
            text: msg.clone().into(),
            tone: LogTone::Error,
          });
          self.build_state = BuildRunState::Failed(msg);
        }
      }
      self.sync_inputs_state(cx);
    }

    if changed {
      if logs_updated && !self.logs.is_empty() {
        self.log_scroll.scroll_to_bottom();
      }
      cx.notify();
    }
  }

  /// 请求协作式取消正在进行的后台打包任务
  fn request_cancel_build(&mut self, cx: &mut Context<Self>) {
    if let Some(flag) = &self.cancel_flag {
      flag.store(true, Ordering::Relaxed);
      cx.notify();
    }
  }

  /// 在后台线程池异步解析并校验 `.exe` / `.dwarfs` 产物结构与 XXH3 摘要
  fn trigger_inspect(&mut self, cx: &mut Context<Self>) {
    let raw = self.inspector_input.read(cx).trimmed().to_string();
    if raw.is_empty() {
      self.inspector_result = None;
      cx.notify();
      return;
    }
    let path = PathBuf::from(raw);
    self.inspector_scanning = true;
    let bg = cx.background_executor().clone();
    self._inspector_task = Some(cx.spawn(async move |this, cx| {
      let res = bg.spawn(async move { inspect_artifact(&path) }).await;
      let _ = this.update(cx, |this, cx| {
        this.inspector_scanning = false;
        this.inspector_result = Some(res);
        cx.notify();
      });
    }));
    cx.notify();
  }

  /// 将检查器当前解析出的已打包 `.exe` 启动配置一键回填到打包构建器表单中
  fn load_inspected_into_builder(&mut self, cx: &mut Context<Self>) {
    if self.is_building() {
      return;
    }
    let Some(Ok(ArtifactInspection::PackagedExe { detail, .. })) = &self.inspector_result else {
      return;
    };
    let lp = detail.launcher_payload.clone();
    let req_admin = detail.requires_admin;
    let show_console = detail.subsystem == SUBSYSTEM_WINDOWS_CUI || lp.exe_console;
    let no_depend = detail.depend_check.length == 0;
    let ver_strings = detail.version_strings.clone();

    self
      .cmd_exe_input
      .update(cx, |it, cx| it.set_text(lp.exe_path, cx));
    self.arg_rows.clear();
    for arg in lp.exe_args {
      self.add_arg_row(arg, cx);
    }
    let wd = lp.exe_workdir.unwrap_or_default();
    self.workdir_input.update(cx, |it, cx| it.set_text(wd, cx));
    let st = lp.exe_started_time.to_string();
    self
      .started_time_input
      .update(cx, |it, cx| it.set_text(st, cx));
    self.external = lp.exe_external;
    self.show_console = show_console;
    self.no_depend = no_depend;
    self.single_instance = lp.exe_single_instance;
    self.req_admin = req_admin;
    self.writable = lp.exe_writable;

    self.info_rows.clear();
    for (k, v) in ver_strings {
      self.add_or_focus_info_row(k, v, cx);
    }

    self.tab = WorkspaceTab::Builder;
    self.show_toast(m!(LoadedIntoBuilderToast), cx);
  }

  /// 渲染顶部全局导航栏（品牌、模式标签页、载体状态徽章、重置、语言与主题切换）
  fn render_top_bar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let (carrier_text, carrier_fg, carrier_bg) = match self.resolve_carrier(cx) {
      Some(PayloadCarrier::CurrentExe) => {
        (m!(CarrierEmbedded), palette.success, palette.success_soft)
      }
      Some(PayloadCarrier::Standalone { .. }) => {
        (m!(CarrierStandalone), palette.accent, palette.accent_soft)
      }
      None => (m!(CarrierMissing), palette.warning, palette.warning_soft),
    };

    let lang_badge = match current_lang() {
      Lang::En => "中文",
      Lang::ZhCn => "EN",
    };
    let theme_label = match self.theme {
      ThemeMode::Dark => m!(ThemeLight),
      ThemeMode::Light => m!(ThemeDark),
    };

    div()
      .w_full()
      .px_5()
      .py_3()
      .bg(palette.panel_bg)
      .border_b_1()
      .border_color(palette.border)
      .flex()
      .flex_row()
      .items_center()
      .justify_between()
      .gap_4()
      .child(
        div()
          .flex()
          .flex_row()
          .items_center()
          .gap_3()
          .child(
            div()
              .size(px(34.0))
              .rounded_lg()
              .bg(palette.accent_soft)
              .border_1()
              .border_color(palette.accent)
              .flex()
              .items_center()
              .justify_center()
              .child(
                svg()
                  .path(icons::BOX)
                  .size(px(19.0))
                  .text_color(palette.accent),
              ),
          )
          .child(
            div()
              .flex()
              .flex_col()
              .child(
                div()
                  .text_size(px(15.0))
                  .font_weight(gpui::FontWeight::BOLD)
                  .text_color(palette.text)
                  .child(m!(AppWindowTitle, env!("CARGO_PKG_VERSION"))),
              )
              .child(
                div()
                  .text_size(px(11.5))
                  .text_color(palette.text_muted)
                  .child(m!(Subtitle)),
              ),
          ),
      )
      .child(
        // 中央双工作区切换胶囊
        div()
          .flex()
          .flex_row()
          .p(px(3.0))
          .rounded_lg()
          .bg(palette.subtle_bg)
          .border_1()
          .border_color(palette.border)
          .gap_1()
          .child(self.render_tab_pill(
            "tab-builder",
            WorkspaceTab::Builder,
            icons::BOX,
            m!(TabBuilder),
            palette,
            cx,
          ))
          .child(self.render_tab_pill(
            "tab-inspector",
            WorkspaceTab::Inspector,
            icons::SEARCH,
            m!(TabInspector),
            palette,
            cx,
          )),
      )
      .child(
        // 右侧工具按钮组
        div()
          .flex()
          .flex_row()
          .items_center()
          .gap_2()
          .when_some(self.toast_message.clone(), |el, msg| {
            el.child(
              div()
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(palette.accent_soft)
                .border_1()
                .border_color(palette.accent)
                .text_size(px(11.5))
                .text_color(palette.accent)
                .child(msg),
            )
          })
          .child(
            div()
              .id("btn-carrier-toggle")
              .px_2p5()
              .py_1()
              .rounded_md()
              .bg(carrier_bg)
              .border_1()
              .border_color(carrier_fg)
              .cursor_pointer()
              .text_size(px(11.5))
              .text_color(carrier_fg)
              .on_click(cx.listener(|this, _, _, cx| {
                if !this.is_building() {
                  this.override_carrier = !this.override_carrier;
                  cx.notify();
                }
              }))
              .child(carrier_text),
          )
          .child(
            render_secondary_btn(
              "btn-reset-form",
              Some(icons::REFRESH),
              m!(BtnReset),
              palette,
            )
            .on_click(cx.listener(|this, _, _, cx| this.reset_form(cx))),
          )
          .child(
            render_secondary_btn("btn-toggle-lang", None, lang_badge, palette)
              .on_click(cx.listener(|this, _, window, cx| this.toggle_language(window, cx))),
          )
          .child(
            render_secondary_btn("btn-toggle-theme", None, theme_label, palette)
              .on_click(cx.listener(|this, _, _, cx| this.toggle_theme(cx))),
          ),
      )
  }

  /// 渲染顶部单个标签页切换按钮
  fn render_tab_pill(
    &self,
    id: &'static str,
    target: WorkspaceTab,
    icon_path: &'static str,
    label: &'static str,
    palette: Palette,
    cx: &mut Context<Self>,
  ) -> impl IntoElement {
    let active = self.tab == target;
    div()
      .id(id)
      .px_3()
      .py_1()
      .rounded_md()
      .cursor_pointer()
      .flex()
      .flex_row()
      .items_center()
      .gap_1p5()
      .bg(if active {
        palette.accent
      } else {
        gpui::transparent_black()
      })
      .hover(|s| if active { s } else { s.bg(palette.hover_bg) })
      .text_size(px(12.5))
      .font_weight(gpui::FontWeight::MEDIUM)
      .text_color(if active {
        palette.on_accent
      } else {
        palette.text_muted
      })
      .on_click(cx.listener(move |this, _, _, cx| {
        this.tab = target;
        cx.notify();
      }))
      .child(svg().path(icon_path).size(px(14.0)).text_color(if active {
        palette.on_accent
      } else {
        palette.text_muted
      }))
      .child(label)
  }

  /// 渲染可选的外部载体（`launcher.exe` / `depend.dwarfs`）配置折叠卡片
  fn render_carrier_card(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let launcher_input = self.carrier_launcher_input.clone();
    let depend_input = self.carrier_depend_input.clone();

    section_card(palette)
      .border_color(palette.warning)
      .child(
        div()
          .flex()
          .flex_row()
          .items_center()
          .justify_between()
          .child(
            div()
              .text_size(px(13.5))
              .font_weight(gpui::FontWeight::SEMIBOLD)
              .text_color(palette.text)
              .child(m!(CarrierPanelTitle)),
          )
          .child(self.render_checkbox(
            "chk-override-carrier",
            self.override_carrier,
            m!(CarrierUseCustom),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.override_carrier = !this.override_carrier;
                cx.notify();
              }
            }),
          )),
      )
      .child(
        div()
          .text_size(px(12.0))
          .text_color(palette.text_muted)
          .child(m!(CarrierHint)),
      )
      .child(
        div()
          .flex()
          .flex_row()
          .gap_3()
          .child(
            div()
              .flex_1()
              .flex()
              .flex_col()
              .gap_1()
              .child(field_label(m!(CarrierLauncherLabel), palette))
              .child(
                div()
                  .flex()
                  .flex_row()
                  .gap_2()
                  .child(div().flex_1().child(self.carrier_launcher_input.clone()))
                  .child(
                    render_secondary_btn(
                      "btn-browse-launcher",
                      Some(icons::FILE),
                      m!(BrowseFile),
                      palette,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                      if !this.is_building() {
                        this.override_carrier = true;
                        this.browse_existing_path(launcher_input.clone(), true, false, None, cx);
                      }
                    })),
                  ),
              ),
          )
          .child(
            div()
              .flex_1()
              .flex()
              .flex_col()
              .gap_1()
              .child(field_label(m!(CarrierDependLabel), palette))
              .child(
                div()
                  .flex()
                  .flex_row()
                  .gap_2()
                  .child(div().flex_1().child(self.carrier_depend_input.clone()))
                  .child(
                    render_secondary_btn(
                      "btn-browse-depend",
                      Some(icons::FILE),
                      m!(BrowseFile),
                      palette,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                      if !this.is_building() {
                        this.override_carrier = true;
                        this.browse_existing_path(depend_input.clone(), true, false, None, cx);
                      }
                    })),
                  ),
              ),
          ),
      )
  }

  /// 渲染第 1 组卡片：源目录 / 镜像选择、自动扫描统计、候选启动程序芯片与输出 `.exe`
  fn render_source_section(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let src_input_dir = self.source_input.clone();
    let src_input_file = self.source_input.clone();
    let out_raw = self.output_input.read(cx).trimmed().to_string();
    let resolved_out = (!out_raw.is_empty()).then(|| {
      ensure_exe_extension(PathBuf::from(&out_raw))
        .to_string_lossy()
        .into_owned()
    });

    let mut card = section_card(palette)
      .child(section_header(icons::FOLDER, m!(SecSourceTitle), palette))
      .child(
        div()
          .px_3()
          .py_2()
          .rounded_md()
          .bg(palette.subtle_bg)
          .border_1()
          .border_dashed()
          .border_color(palette.border)
          .text_size(px(12.0))
          .text_color(palette.text_muted)
          .child(m!(DropHint)),
      )
      .child(
        div()
          .flex()
          .flex_col()
          .gap_1p5()
          .child(field_label(m!(SourceLabel), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_2()
              .child(div().flex_1().child(self.source_input.clone()))
              .child(
                render_secondary_btn(
                  "btn-browse-src-dir",
                  Some(icons::FOLDER),
                  m!(BrowseDir),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.browse_existing_path(src_input_dir.clone(), false, true, None, cx);
                  }
                })),
              )
              .child(
                render_secondary_btn(
                  "btn-browse-src-dwarfs",
                  Some(icons::FILE),
                  m!(BrowseDwarfs),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.browse_existing_path(src_input_file.clone(), true, false, None, cx);
                  }
                })),
              ),
          ),
      );

    // 源目录 / 镜像实时元数据与候选启动程序一键点选条
    if self.source_scanning {
      card = card.child(
        div()
          .text_size(px(12.0))
          .text_color(palette.accent)
          .child(m!(ScanningSource)),
      );
    } else if let Some(summary) = &self.source_summary {
      let (stats_line, stats_color) = match summary.kind {
        SourceKind::Directory => (
          m!(
            SourceStatsDir,
            summary.file_count,
            summary.dir_count,
            summary.symlink_count,
            show_length(summary.logical_bytes)
          ),
          palette.accent,
        ),
        SourceKind::DwarfsArchive => (
          m!(
            SourceStatsDwarfs,
            summary.file_count,
            summary.dir_count,
            show_length(summary.archive_bytes.unwrap_or(0)),
            show_length(summary.logical_bytes)
          ),
          palette.success,
        ),
        SourceKind::RawFile => (
          m!(
            SourceStatsRaw,
            show_length(summary.archive_bytes.unwrap_or(0))
          ),
          palette.warning,
        ),
      };

      let mut summary_box = div()
        .p_2p5()
        .rounded_md()
        .bg(palette.subtle_bg)
        .border_1()
        .border_color(palette.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
          div()
            .text_size(px(12.0))
            .text_color(stats_color)
            .child(stats_line),
        );

      if !summary.candidate_executables.is_empty() {
        let current_cmd = self.cmd_exe_input.read(cx).trimmed().to_string();
        summary_box = summary_box
          .child(
            div()
              .text_size(px(11.5))
              .text_color(palette.text_muted)
              .child(m!(QuickPickExe)),
          )
          .child(
            div().flex().flex_row().flex_wrap().gap_1p5().children(
              summary
                .candidate_executables
                .iter()
                .take(16)
                .enumerate()
                .map(|(ix, cand)| {
                  let cand_str = cand.clone();
                  let selected = current_cmd == cand_str;
                  div()
                    .id(("cand-exe", ix))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if selected {
                      palette.accent
                    } else {
                      palette.border
                    })
                    .bg(if selected {
                      palette.accent_soft
                    } else {
                      palette.card_bg
                    })
                    .hover(|s| s.bg(palette.hover_bg))
                    .text_size(px(11.5))
                    .text_color(if selected {
                      palette.accent
                    } else {
                      palette.text
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                      if !this.is_building() {
                        let val = cand_str.clone();
                        this.external = false;
                        this.cmd_exe_input.update(cx, |it, cx| it.set_text(val, cx));
                        cx.notify();
                      }
                    }))
                    .child(cand.clone())
                }),
            ),
          );
      }
      card = card.child(summary_box);
    }

    card.child(
      div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(field_label(m!(OutputLabel), palette))
        .child(
          div()
            .flex()
            .flex_row()
            .gap_2()
            .child(div().flex_1().child(self.output_input.clone()))
            .child(
              render_secondary_btn(
                "btn-browse-output",
                Some(icons::FILE),
                m!(BrowseSave),
                palette,
              )
              .on_click(cx.listener(|this, _, _, cx| this.browse_output_save_path(cx))),
            ),
        )
        .when_some(resolved_out, |el, norm| {
          el.child(
            div()
              .text_size(px(11.5))
              .text_color(palette.text_muted)
              .child(m!(OutputResolved, norm)),
          )
        }),
    )
  }

  /// 渲染第 2 组卡片：启动程序、结构化参数列表、`{}` 占位展开预览、工作目录与运行标志
  fn render_launch_section(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let cmd_input = self.cmd_exe_input.clone();
    let raw_args: Vec<String> = self
      .arg_rows
      .iter()
      .map(|r| r.input.read(cx).text().to_string())
      .filter(|s| !s.is_empty())
      .collect();
    let expanded_preview = if !raw_args.is_empty() {
      let expanded = format_args(&raw_args, Path::new(r"C:\Temp\Ab3xY9"));
      let cmd = self.cmd_exe_input.read(cx).trimmed();
      Some(format!(
        "{} {}",
        if cmd.is_empty() { "<COMMAND>" } else { cmd },
        expanded
          .iter()
          .map(|a| if a.contains(' ') {
            format!("\"{a}\"")
          } else {
            a.clone()
          })
          .collect::<Vec<_>>()
          .join(" ")
      ))
    } else {
      None
    };

    section_card(palette)
      .child(section_header(icons::PLAY, m!(SecLaunchTitle), palette))
      .child(
        // 快速粘贴整条命令行自动拆分栏
        div()
          .flex()
          .flex_row()
          .gap_2()
          .child(div().flex_1().child(self.quick_split_input.clone()))
          .child(
            render_secondary_btn(
              "btn-split-cmdline",
              Some(icons::TERMINAL),
              m!(BtnParseCmdLine),
              palette,
            )
            .on_click(cx.listener(|this, _, _, cx| this.apply_quick_split(cx))),
          ),
      )
      .child(
        div()
          .flex()
          .flex_col()
          .gap_1p5()
          .child(field_label(m!(CmdExeLabel), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_2()
              .child(div().flex_1().child(self.cmd_exe_input.clone()))
              .child(
                render_secondary_btn(
                  "btn-browse-cmd-exe",
                  Some(icons::FILE),
                  m!(BrowseFile),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.browse_existing_path(
                      cmd_input.clone(),
                      true,
                      false,
                      Some(Self::relativize_picked_command),
                      cx,
                    );
                  }
                })),
              ),
          ),
      )
      .child(
        // 独立固定参数列表（保证含空格参数不被误拆）
        div()
          .flex()
          .flex_col()
          .gap_2()
          .child(
            div()
              .flex()
              .flex_row()
              .items_center()
              .justify_between()
              .gap_2()
              .child(field_label(&m!(ArgsLabel,), palette))
              .child(
                div()
                  .flex()
                  .flex_row()
                  .gap_1p5()
                  .child(
                    render_secondary_btn("btn-add-arg", Some(icons::PLUS), m!(BtnAddArg), palette)
                      .on_click(cx.listener(|this, _, _, cx| this.add_arg_row("", cx))),
                  )
                  .child(
                    render_secondary_btn(
                      "btn-add-root-arg",
                      Some(icons::PLUS),
                      &m!(BtnAddRootArg,),
                      palette,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.add_arg_row(r"{}\", cx))),
                  ),
              ),
          )
          .children(self.arg_rows.iter().enumerate().map(|(ix, row)| {
            div()
              .id(("arg-row", row.id))
              .flex()
              .flex_row()
              .items_center()
              .gap_2()
              .child(
                div()
                  .w(px(28.0))
                  .text_size(px(11.5))
                  .text_color(palette.text_muted)
                  .child(format!("#{}", ix + 1)),
              )
              .child(div().flex_1().child(row.input.clone()))
              .child(
                render_secondary_btn(("btn-del-arg", row.id), Some(icons::TRASH), "", palette)
                  .on_click(cx.listener(move |this, _, _, cx| this.remove_arg_row(ix, cx))),
              )
          }))
          .when_some(expanded_preview, |el, preview| {
            el.child(
              div()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .bg(palette.subtle_bg)
                .border_1()
                .border_color(palette.border)
                .text_size(px(11.5))
                .text_color(palette.accent)
                .child(m!(RuntimePreview, preview)),
            )
          }),
      )
      .child(
        // 工作目录 + 启动成功判定秒数并排布局
        div()
          .flex()
          .flex_row()
          .gap_3()
          .child(
            div()
              .flex_1()
              .flex()
              .flex_col()
              .gap_1p5()
              .child(field_label(m!(WorkdirLabel), palette))
              .child(
                div()
                  .flex()
                  .flex_row()
                  .gap_2()
                  .child(div().flex_1().child(self.workdir_input.clone()))
                  .child(
                    render_secondary_btn("btn-workdir-dot", None, m!(BtnUseDot), palette).on_click(
                      cx.listener(|this, _, _, cx| {
                        if !this.is_building() {
                          this.workdir_input.update(cx, |it, cx| it.set_text(".", cx));
                        }
                      }),
                    ),
                  ),
              ),
          )
          .child(
            div()
              .w(px(260.0))
              .flex()
              .flex_col()
              .gap_1p5()
              .child(field_label(m!(StartedTimeLabel), palette))
              .child(
                div()
                  .flex()
                  .flex_row()
                  .items_center()
                  .gap_1p5()
                  .child(div().w(px(84.0)).child(self.started_time_input.clone()))
                  .children([0u16, 2, 5, 10].into_iter().map(|sec| {
                    let cur = self.started_time_input.read(cx).trimmed() == sec.to_string();
                    div()
                      .id(("started-sec", sec as usize))
                      .px_2()
                      .py_1()
                      .rounded_md()
                      .cursor_pointer()
                      .border_1()
                      .border_color(if cur { palette.accent } else { palette.border })
                      .bg(if cur {
                        palette.accent_soft
                      } else {
                        palette.subtle_bg
                      })
                      .text_size(px(11.5))
                      .text_color(if cur {
                        palette.accent
                      } else {
                        palette.text_muted
                      })
                      .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.is_building() {
                          let s = sec.to_string();
                          this
                            .started_time_input
                            .update(cx, |it, cx| it.set_text(s, cx));
                        }
                      }))
                      .child(format!("{sec}s"))
                  })),
              ),
          ),
      )
      .child(
        // 三个布尔运行开关卡片
        div()
          .flex()
          .flex_col()
          .gap_2()
          .child(self.render_toggle_row(
            "tog-external",
            self.external,
            m!(OptExternal),
            m!(OptExternalDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.external = !this.external;
                cx.notify();
              }
            }),
          ))
          .child(self.render_toggle_row(
            "tog-console",
            self.show_console,
            m!(OptShowConsole),
            m!(OptShowConsoleDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.show_console = !this.show_console;
                cx.notify();
              }
            }),
          ))
          .child(self.render_toggle_row(
            "tog-no-depend",
            self.no_depend,
            m!(OptNoDepend),
            m!(OptNoDependDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.no_depend = !this.no_depend;
                cx.notify();
              }
            }),
          ))
          .child(self.render_toggle_row(
            "tog-single-instance",
            self.single_instance,
            m!(OptSingleInstance),
            m!(OptSingleInstanceDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.single_instance = !this.single_instance;
                cx.notify();
              }
            }),
          )),
      )
  }

  /// 文件选择器选中了源目录内的可执行文件时，若未开启 `-e` 则自动转换为相对源目录的路径
  fn relativize_picked_command(&mut self, cx: &mut Context<Self>) {
    if self.external {
      return;
    }
    let src = self.source_input.read(cx).trimmed().to_string();
    let cmd = self.cmd_exe_input.read(cx).trimmed().to_string();
    if src.is_empty() || cmd.is_empty() {
      return;
    }
    let src_path = Path::new(&src);
    let cmd_path = Path::new(&cmd);
    if src_path.is_dir()
      && let Ok(rel) = cmd_path.strip_prefix(src_path)
    {
      let rel_win = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(r"\");
      self
        .cmd_exe_input
        .update(cx, |it, cx| it.set_text(rel_win, cx));
    }
  }

  /// 渲染第 3 组卡片：内置 ZSTD（1–22，默认 22）/ `mkdwarfs`（1–9，默认 7）自适应压缩等级与 4 种可写层单选卡片
  fn render_image_section(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let source_is_file = matches!(
      self.source_summary.as_ref().map(|s| s.kind),
      Some(SourceKind::DwarfsArchive | SourceKind::RawFile)
    );

    let (min_lvl, max_lvl) = compress_level_bounds(self.use_mkdwarfs);
    let compress_title = if self.use_mkdwarfs {
      m!(MkdwarfsCompressLabel, self.compress_level)
    } else {
      m!(CompressLabel, self.compress_level)
    };
    let zstd_presets = [
      (3, m!(PresetFast)),
      (7, m!(PresetBalanced)),
      (15, m!(PresetHigh)),
      (22, m!(PresetUltra)),
    ];
    let mk_presets = [
      (3, m!(MkPresetFast)),
      (6, m!(MkPresetFastMount)),
      (7, m!(MkPresetDefault)),
    ];
    let presets: &[(i32, &str)] = if self.use_mkdwarfs {
      &mk_presets
    } else {
      &zstd_presets
    };
    let show_mk_lzma_warn =
      !source_is_file && self.use_mkdwarfs && self.compress_level >= MKDWARFS_LZMA_WARN_LEVEL;

    let mkdwarfs_desc = if self.mkdwarfs_available {
      m!(MkdwarfsFound)
    } else {
      m!(MkdwarfsMissing)
    };

    let writable_modes = [
      (
        "wr-none",
        WritableType::None,
        m!(WriteNoneTitle),
        m!(WriteNoneDesc),
      ),
      (
        "wr-save",
        WritableType::Save,
        m!(WriteSaveTitle),
        m!(WriteSaveDesc),
      ),
      (
        "wr-temp",
        WritableType::Temp,
        m!(WriteTempTitle),
        m!(WriteTempDesc),
      ),
      (
        "wr-mem",
        WritableType::Memory,
        m!(WriteMemTitle),
        m!(WriteMemDesc),
      ),
    ];

    section_card(palette)
      .child(section_header(icons::BOX, m!(SecImageTitle), palette))
      .child(
        div()
          .p_3()
          .rounded_md()
          .bg(palette.subtle_bg)
          .border_1()
          .border_color(if show_mk_lzma_warn {
            palette.warning
          } else {
            palette.border
          })
          .flex()
          .flex_col()
          .gap_2p5()
          .child(
            div()
              .flex()
              .flex_row()
              .flex_wrap()
              .items_center()
              .justify_between()
              .gap_2()
              .child(
                div()
                  .text_size(px(12.5))
                  .font_weight(gpui::FontWeight::MEDIUM)
                  .text_color(palette.text)
                  .child(compress_title),
              )
              .child(div().flex().flex_row().flex_wrap().gap_1p5().children(
                presets.iter().copied().map(|(lvl, label)| {
                  let active = self.compress_level == lvl && !source_is_file;
                  div()
                    .id(("preset-lvl", lvl as usize))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if active {
                      palette.accent
                    } else {
                      palette.border
                    })
                    .bg(if active {
                      palette.accent_soft
                    } else {
                      palette.card_bg
                    })
                    .text_size(px(11.5))
                    .text_color(if active {
                      palette.accent
                    } else {
                      palette.text_muted
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                      if !this.is_building() {
                        this.compress_level = lvl;
                        cx.notify();
                      }
                    }))
                    .child(label)
                }),
              )),
          )
          .child(
            // 按当前打包后端动态展示 1..=22（ZSTD）或 1..=9（mkdwarfs）等级点阵条，8–9 级以琥珀色提示 LZMA 风险
            div()
              .flex()
              .flex_row()
              .items_center()
              .gap_1()
              .child(
                render_secondary_btn("btn-lvl-dec", None, "−", palette).on_click(cx.listener(
                  move |this, _, _, cx| {
                    if !this.is_building() && this.compress_level > min_lvl {
                      this.compress_level -= 1;
                      cx.notify();
                    }
                  },
                )),
              )
              .children((min_lvl..=max_lvl).map(|lvl| {
                let filled = lvl <= self.compress_level && !source_is_file;
                let exact = lvl == self.compress_level && !source_is_file;
                let is_lzma_tier = self.use_mkdwarfs && lvl >= MKDWARFS_LZMA_WARN_LEVEL;
                let active_fg = if is_lzma_tier {
                  palette.warning
                } else {
                  palette.accent
                };
                let active_soft = if is_lzma_tier {
                  palette.warning_soft
                } else {
                  palette.accent_soft
                };
                div()
                  .id(("zstd-step", lvl as usize))
                  .flex_1()
                  .h(px(22.0))
                  .rounded_sm()
                  .cursor_pointer()
                  .flex()
                  .items_center()
                  .justify_center()
                  .border_1()
                  .border_color(if exact || (is_lzma_tier && !source_is_file) {
                    active_fg
                  } else {
                    palette.border
                  })
                  .bg(if exact {
                    active_fg
                  } else if filled {
                    active_soft
                  } else {
                    palette.card_bg
                  })
                  .text_size(px(10.0))
                  .text_color(if exact {
                    palette.on_accent
                  } else if filled || (is_lzma_tier && !source_is_file) {
                    active_fg
                  } else {
                    palette.text_muted
                  })
                  .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.is_building() {
                      this.compress_level = lvl;
                      cx.notify();
                    }
                  }))
                  .child(lvl.to_string())
              }))
              .child(
                render_secondary_btn("btn-lvl-inc", None, "+", palette).on_click(cx.listener(
                  move |this, _, _, cx| {
                    if !this.is_building() && this.compress_level < max_lvl {
                      this.compress_level += 1;
                      cx.notify();
                    }
                  },
                )),
              ),
          )
          .when(show_mk_lzma_warn, |el| {
            el.child(
              div()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .bg(palette.warning_soft)
                .border_1()
                .border_color(palette.warning)
                .text_size(px(11.5))
                .text_color(palette.warning)
                .child(m!(WarnMkdwarfsLzma)),
            )
          })
          .when(source_is_file, |el| {
            el.child(
              div()
                .text_size(px(11.5))
                .text_color(palette.warning)
                .child(m!(CompressSkippedNote)),
            )
          }),
      )
      .child(self.render_toggle_row(
        "tog-mkdwarfs",
        self.use_mkdwarfs,
        m!(OptMkdwarfs),
        mkdwarfs_desc,
        palette,
        cx.listener(|this, _, _, cx| {
          if !this.is_building() {
            this.use_mkdwarfs = !this.use_mkdwarfs;
            this.compress_level =
              switch_mkdwarfs_compress_level(this.compress_level, this.use_mkdwarfs);
            cx.notify();
          }
        }),
      ))
      .child(
        div()
          .flex()
          .flex_col()
          .gap_2()
          .child(field_label(m!(WritableTitle), palette))
          .child(div().flex().flex_row().flex_wrap().gap_2().children(
            writable_modes.into_iter().map(|(id, mode, title, desc)| {
              let selected = self.writable == mode;
              div()
                .id(id)
                .w(px(250.0))
                .flex_grow(1.0)
                .p_2p5()
                .rounded_md()
                .cursor_pointer()
                .border_1()
                .border_color(if selected {
                  palette.accent
                } else {
                  palette.border
                })
                .bg(if selected {
                  palette.accent_soft
                } else {
                  palette.subtle_bg
                })
                .hover(|s| if selected { s } else { s.bg(palette.hover_bg) })
                .flex()
                .flex_col()
                .gap_1()
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.writable = mode;
                    cx.notify();
                  }
                }))
                .child(
                  div()
                    .text_size(px(12.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(if selected {
                      palette.accent
                    } else {
                      palette.text
                    })
                    .child(title),
                )
                .child(
                  div()
                    .text_size(px(11.5))
                    .text_color(palette.text_muted)
                    .child(desc),
                )
            }),
          )),
      )
  }

  /// 渲染第 4 组卡片：PE 资源（管理员权限、复制版本/图标、自定义图标/清单、动态 `KEY=VALUE` 版本表）
  fn render_pe_section(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let icon_input = self.set_icon_input.clone();
    let icon_clear = self.set_icon_input.clone();
    let manifest_input = self.set_manifest_input.clone();
    let manifest_clear = self.set_manifest_input.clone();

    let has_custom_manifest = !self.set_manifest_input.read(cx).trimmed().is_empty();
    let source_not_dir = self
      .source_summary
      .as_ref()
      .is_some_and(|s| s.kind != SourceKind::Directory);

    section_card(palette)
      .child(section_header(icons::SHIELD, m!(SecPeTitle), palette))
      .child(
        div()
          .flex()
          .flex_col()
          .gap_2()
          .child(self.render_toggle_row(
            "tog-req-admin",
            self.req_admin,
            m!(OptReqAdmin),
            m!(OptReqAdminDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.req_admin = !this.req_admin;
                cx.notify();
              }
            }),
          ))
          .child(self.render_toggle_row(
            "tog-copy-info",
            self.copy_info,
            m!(OptCopyInfo),
            m!(OptCopyInfoDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.copy_info = !this.copy_info;
                cx.notify();
              }
            }),
          ))
          .child(self.render_toggle_row(
            "tog-copy-icon",
            self.copy_icon,
            m!(OptCopyIcon),
            m!(OptCopyIconDesc),
            palette,
            cx.listener(|this, _, _, cx| {
              if !this.is_building() {
                this.copy_icon = !this.copy_icon;
                cx.notify();
              }
            }),
          )),
      )
      .when(
        (self.copy_info || self.copy_icon) && (source_not_dir || self.external),
        |el| {
          el.child(
            div()
              .px_2p5()
              .py_1p5()
              .rounded_md()
              .bg(palette.warning_soft)
              .border_1()
              .border_color(palette.warning)
              .text_size(px(11.5))
              .text_color(palette.warning)
              .child(m!(CopyOnArchiveWarn)),
          )
        },
      )
      .child(
        // 自定义图标文件 --set-icon
        div()
          .flex()
          .flex_col()
          .gap_1p5()
          .child(field_label(m!(SetIconLabel), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_2()
              .child(div().flex_1().child(self.set_icon_input.clone()))
              .child(
                render_secondary_btn(
                  "btn-browse-icon",
                  Some(icons::FILE),
                  m!(BrowseFile),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.browse_existing_path(icon_input.clone(), true, false, None, cx);
                  }
                })),
              )
              .child(
                render_secondary_btn("btn-clear-icon", None, m!(Clear), palette).on_click(
                  cx.listener(move |this, _, _, cx| {
                    if !this.is_building() {
                      icon_clear.update(cx, |it, cx| it.set_text("", cx));
                    }
                  }),
                ),
              ),
          ),
      )
      .child(
        // 自定义清单文件 --set-manifest
        div()
          .flex()
          .flex_col()
          .gap_1p5()
          .child(field_label(m!(SetManifestLabel), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_2()
              .child(div().flex_1().child(self.set_manifest_input.clone()))
              .child(
                render_secondary_btn(
                  "btn-browse-manifest",
                  Some(icons::FILE),
                  m!(BrowseFile),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  if !this.is_building() {
                    this.browse_existing_path(manifest_input.clone(), true, false, None, cx);
                  }
                })),
              )
              .child(
                render_secondary_btn("btn-clear-manifest", None, m!(Clear), palette).on_click(
                  cx.listener(move |this, _, _, cx| {
                    if !this.is_building() {
                      manifest_clear.update(cx, |it, cx| it.set_text("", cx));
                    }
                  }),
                ),
              ),
          )
          .when(self.req_admin && has_custom_manifest, |el| {
            el.child(
              div()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .bg(palette.warning_soft)
                .border_1()
                .border_color(palette.warning)
                .text_size(px(11.5))
                .text_color(palette.warning)
                .child(m!(ManifestOverrideWarn)),
            )
          }),
      )
      .child(
        // --set-info KEY=VALUE 动态键值表
        div()
          .flex()
          .flex_col()
          .gap_2()
          .child(
            div()
              .flex()
              .flex_row()
              .items_center()
              .justify_between()
              .child(field_label(m!(SetInfoTitle), palette))
              .child(
                render_secondary_btn(
                  "btn-add-info-row",
                  Some(icons::PLUS),
                  m!(BtnAddInfo),
                  palette,
                )
                .on_click(cx.listener(|this, _, _, cx| this.add_or_focus_info_row("", "", cx))),
              ),
          )
          .child(
            // 常用 PE 版本键一键添加芯片
            div().flex().flex_row().flex_wrap().gap_1p5().children(
              COMMON_VERSION_KEYS
                .iter()
                .enumerate()
                .map(|(ix, &(key, def_val))| {
                  div()
                    .id(("preset-info-key", ix))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.subtle_bg)
                    .hover(|s| s.bg(palette.hover_bg))
                    .text_size(px(11.0))
                    .text_color(palette.text_muted)
                    .on_click(cx.listener(move |this, _, _, cx| {
                      this.add_or_focus_info_row(key, def_val, cx);
                    }))
                    .child(format!("+ {key}"))
                }),
            ),
          )
          .children(self.info_rows.iter().enumerate().map(|(ix, row)| {
            let key_text = row.key.read(cx).trimmed().to_string();
            let val_text = row.value.read(cx).text().to_string();
            let ver_preview =
              matches!(key_text.as_str(), "FileVersion" | "ProductVersion").then(|| {
                let segs = parse_version_segments(&val_text);
                m!(BinaryVerPreview, segs[0], segs[1], segs[2], segs[3])
              });

            div()
              .id(("info-row", row.id))
              .flex()
              .flex_col()
              .gap_1()
              .child(
                div()
                  .flex()
                  .flex_row()
                  .items_center()
                  .gap_2()
                  .child(div().w(px(170.0)).child(row.key.clone()))
                  .child(div().text_color(palette.text_muted).child("="))
                  .child(div().flex_1().child(row.value.clone()))
                  .child(
                    render_secondary_btn(("btn-del-info", row.id), Some(icons::TRASH), "", palette)
                      .on_click(cx.listener(move |this, _, _, cx| this.remove_info_row(ix, cx))),
                  ),
              )
              .when_some(ver_preview, |el, ver_str| {
                el.child(
                  div()
                    .text_size(px(11.0))
                    .text_color(palette.accent)
                    .child(ver_str),
                )
              })
          })),
      )
  }

  /// 渲染右侧固定边栏（构建状态机控制卡 + 等效 CLI 命令实时预览卡 + 虚拟化实时日志卡）
  fn render_right_sidebar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let preflight = self.validate_preflight(cx);
    let can_build = preflight.errors.is_empty() && !self.is_building();

    let cli_preview = match self.collect_pack_options(cx) {
      Ok(opts) => format_cli_command(&opts, self.cli_shell),
      Err(_) => format_cli_command(&PackOptions::default(), self.cli_shell),
    };
    let cli_to_copy = cli_preview.clone();

    let elapsed_badge = if let BuildRunState::Running { started_at, .. } = &self.build_state {
      Some(format!("{:.1}s", started_at.elapsed().as_secs_f64()))
    } else {
      None
    };

    let (stage_label, stage_pct, stage_color) = match &self.build_state {
      BuildRunState::Idle => (m!(StageIdle).to_string(), 0.0f32, palette.text_muted),
      BuildRunState::Running { stage, .. } => match stage {
        PackStage::BuildImage => (m!(StageBuildImage).to_string(), 0.30, palette.accent),
        PackStage::RewriteLauncherPe => (m!(StageRewritePe).to_string(), 0.55, palette.accent),
        PackStage::WriteDependencies => (m!(StageWriteDepend).to_string(), 0.70, palette.accent),
        PackStage::WriteAppImage => (m!(StageWriteImage).to_string(), 0.88, palette.accent),
        PackStage::FinalizePayload => (m!(StageFinalize).to_string(), 0.96, palette.accent),
        PackStage::Complete => (m!(StageDone).to_string(), 1.0, palette.success),
      },
      BuildRunState::Succeeded { .. } => (m!(StageDone).to_string(), 1.0, palette.success),
      BuildRunState::Cancelled => (m!(StageCancelled).to_string(), 0.0, palette.warning),
      BuildRunState::Failed(_) => (m!(StageFailed).to_string(), 1.0, palette.danger),
    };

    let mut control_card =
      section_card(palette).child(section_header(icons::PLAY, m!(CtrlTitle), palette));

    // 预检错误 / 告警清单
    if !self.is_building() {
      if preflight.errors.is_empty() {
        control_card = control_card.child(
          div()
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .bg(palette.success_soft)
            .border_1()
            .border_color(palette.success)
            .text_size(px(11.5))
            .text_color(palette.success)
            .child(m!(ReadyToBuild)),
        );
      } else {
        control_card = control_card.child(
          div()
            .p_2p5()
            .rounded_md()
            .bg(palette.danger_soft)
            .border_1()
            .border_color(palette.danger)
            .flex()
            .flex_col()
            .gap_1()
            .children(preflight.errors.into_iter().map(|err| {
              div()
                .text_size(px(11.5))
                .text_color(palette.danger)
                .child(format!("• {err}"))
            })),
        );
      }
      if !preflight.warnings.is_empty() {
        control_card = control_card.child(
          div()
            .p_2p5()
            .rounded_md()
            .bg(palette.warning_soft)
            .border_1()
            .border_color(palette.warning)
            .flex()
            .flex_col()
            .gap_1()
            .children(preflight.warnings.into_iter().map(|warn| {
              div()
                .text_size(px(11.5))
                .text_color(palette.warning)
                .child(format!("! {warn}"))
            })),
        );
      }
    }

    // 主构建 / 取消按钮
    if self.is_building() {
      control_card = control_card.child(
        div()
          .id("btn-cancel-build")
          .w_full()
          .py_2()
          .rounded_md()
          .cursor_pointer()
          .bg(palette.danger)
          .flex()
          .items_center()
          .justify_center()
          .text_size(px(13.5))
          .font_weight(gpui::FontWeight::BOLD)
          .text_color(palette.on_accent)
          .on_click(cx.listener(|this, _, _, cx| this.request_cancel_build(cx)))
          .child(m!(BtnCancelBuild)),
      );
    } else {
      control_card = control_card.child(
        div()
          .id("btn-start-build")
          .w_full()
          .py_2()
          .rounded_md()
          .cursor(if can_build {
            gpui::CursorStyle::PointingHand
          } else {
            gpui::CursorStyle::Arrow
          })
          .bg(if can_build {
            palette.accent
          } else {
            palette.border
          })
          .hover(|s| {
            if can_build {
              s.bg(palette.accent_hover)
            } else {
              s
            }
          })
          .flex()
          .flex_row()
          .items_center()
          .justify_center()
          .gap_2()
          .text_size(px(13.5))
          .font_weight(gpui::FontWeight::BOLD)
          .text_color(if can_build {
            palette.on_accent
          } else {
            palette.text_muted
          })
          .on_click(cx.listener(|this, _, _, cx| this.start_build(cx)))
          .child(
            svg()
              .path(icons::PLAY)
              .size(px(14.0))
              .text_color(if can_build {
                palette.on_accent
              } else {
                palette.text_muted
              }),
          )
          .child(m!(BtnStartBuild)),
      );
    }

    // 进度条与阶段/产物摘要
    control_card = control_card.child(
      div()
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
          div()
            .flex()
            .flex_row()
            .justify_between()
            .text_size(px(12.0))
            .text_color(stage_color)
            .child(stage_label)
            .child(match elapsed_badge {
              Some(el) => format!("{el} · {:.0}%", stage_pct * 100.0),
              None => format!("{:.0}%", stage_pct * 100.0),
            }),
        )
        .child(
          div()
            .w_full()
            .h(px(7.0))
            .rounded_full()
            .bg(palette.subtle_bg)
            .overflow_hidden()
            .child(div().h_full().w(gpui::relative(stage_pct)).bg(stage_color)),
        ),
    );

    match &self.build_state {
      BuildRunState::Running {
        files_done,
        dirs_done,
        bytes_done,
        current_target,
        ..
      } if *files_done > 0 || *dirs_done > 0 => {
        control_card = control_card.child(
          div()
            .text_size(px(11.5))
            .text_color(palette.text_muted)
            .child(format!(
              "{} {}",
              m!(
                ProgressFiles,
                files_done,
                dirs_done,
                show_length(*bytes_done)
              ),
              if current_target.is_empty() {
                String::new()
              } else {
                format!("({current_target})")
              }
            )),
        );
      }
      BuildRunState::Succeeded {
        report,
        elapsed_secs,
      } => {
        let out_reveal = report.output_path.clone();
        let out_inspect = report.output_path.clone();
        control_card = control_card.child(
          div()
            .p_2p5()
            .rounded_md()
            .bg(palette.success_soft)
            .border_1()
            .border_color(palette.success)
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
              div()
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.success)
                .child(m!(
                  BuildResultSummary,
                  report.output_path.display(),
                  show_length(report.output_length),
                  elapsed_secs
                )),
            )
            .child(
              div()
                .text_size(px(11.5))
                .text_color(palette.text_muted)
                .child(m!(
                  BuildResultBreakdown,
                  show_length(report.launcher_length),
                  show_length(report.depend_length),
                  show_length(report.image_length)
                )),
            )
            .child(
              div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                  render_secondary_btn(
                    "btn-reveal-out",
                    Some(icons::FOLDER),
                    m!(BtnRevealOutput),
                    palette,
                  )
                  .on_click(cx.listener(move |_, _, _, cx| {
                    cx.reveal_path(&out_reveal);
                  })),
                )
                .child(
                  render_secondary_btn(
                    "btn-inspect-out",
                    Some(icons::SEARCH),
                    m!(BtnInspectOutput),
                    palette,
                  )
                  .on_click(cx.listener(move |this, _, _, cx| {
                    let s = out_inspect.to_string_lossy().to_string();
                    this.tab = WorkspaceTab::Inspector;
                    this.inspector_input.update(cx, |it, cx| it.set_text(s, cx));
                    this.trigger_inspect(cx);
                  })),
                ),
            ),
        );
      }
      BuildRunState::Failed(err_msg) => {
        control_card = control_card.child(
          div()
            .p_2p5()
            .rounded_md()
            .bg(palette.danger_soft)
            .border_1()
            .border_color(palette.danger)
            .text_size(px(11.5))
            .text_color(palette.danger)
            .child(err_msg.clone()),
        );
      }
      _ => {}
    }

    let control_card = control_card.flex_shrink_0();

    // 等效 CLI 命令预览卡片（限制最大预览高度并支持内部纵向滚动，避免挤压下方日志区）
    let cli_card = section_card(palette)
      .flex_shrink_0()
      .child(
        div()
          .flex()
          .flex_row()
          .items_center()
          .justify_between()
          .child(section_header(
            icons::TERMINAL,
            m!(CliPreviewTitle),
            palette,
          ))
          .child(
            div()
              .flex()
              .flex_row()
              .items_center()
              .gap_1()
              .children(
                [
                  ("sh-bash", CliShell::Bash, "Bash"),
                  ("sh-ps", CliShell::PowerShell, "PS"),
                  ("sh-cmd", CliShell::Cmd, "CMD"),
                ]
                .into_iter()
                .map(|(id, sh, label)| {
                  let active = self.cli_shell == sh;
                  div()
                    .id(id)
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if active {
                      palette.accent
                    } else {
                      palette.border
                    })
                    .bg(if active {
                      palette.accent_soft
                    } else {
                      palette.subtle_bg
                    })
                    .text_size(px(11.0))
                    .text_color(if active {
                      palette.accent
                    } else {
                      palette.text_muted
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                      this.cli_shell = sh;
                      cx.notify();
                    }))
                    .child(label)
                }),
              )
              .child(
                render_secondary_btn("btn-copy-cli", Some(icons::COPY), m!(BtnCopyCli), palette)
                  .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(cli_to_copy.clone()));
                    this.show_toast(m!(CopiedToast), cx);
                  })),
              ),
          ),
      )
      .child(
        div()
          .id("cli-preview-scroll")
          .max_h(px(120.0))
          .overflow_y_scroll()
          .p_2p5()
          .rounded_md()
          .bg(palette.input_bg)
          .border_1()
          .border_color(palette.border)
          .text_size(px(11.5))
          .line_height(px(18.0))
          .text_color(palette.accent)
          .child(cli_preview),
      );

    // 实时构建日志卡片（支持多行路径完整折行显示、内部纵向滚动与一键滚到底部）
    let log_count = self.logs.len();
    let log_card = section_card(palette)
      .flex_1()
      .min_h(px(240.0))
      .overflow_hidden()
      .child(
        div()
          .flex_shrink_0()
          .flex()
          .flex_row()
          .items_center()
          .justify_between()
          .child(section_header(icons::TERMINAL, m!(LogTitle), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_1p5()
              .when(log_count > 0, |el| {
                el.child(
                  render_secondary_btn(
                    "btn-scroll-bottom",
                    Some(icons::ARROW_DOWN),
                    m!(BtnScrollBottom),
                    palette,
                  )
                  .on_click(cx.listener(|this, _, _, cx| {
                    this.sidebar_scroll.scroll_to_bottom();
                    this.log_scroll.scroll_to_bottom();
                    cx.notify();
                  })),
                )
              })
              .child(
                render_secondary_btn("btn-copy-logs", Some(icons::COPY), m!(BtnCopyLog), palette)
                  .on_click(cx.listener(|this, _, _, cx| {
                    let all = this
                      .logs
                      .iter()
                      .map(|l| format!("{} {}", l.prefix, l.text))
                      .collect::<Vec<_>>()
                      .join("\n");
                    cx.write_to_clipboard(ClipboardItem::new_string(all));
                    this.show_toast(m!(CopiedToast), cx);
                  })),
              )
              .child(
                render_secondary_btn(
                  "btn-clear-logs",
                  Some(icons::TRASH),
                  m!(BtnClearLog),
                  palette,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                  this.logs.clear();
                  cx.notify();
                })),
              ),
          ),
      )
      .child(
        div()
          .id("build-log-scroll")
          .flex_1()
          .min_h(px(0.0))
          .w_full()
          .p_2p5()
          .rounded_md()
          .bg(palette.input_bg)
          .border_1()
          .border_color(palette.border)
          .overflow_y_scroll()
          .track_scroll(&self.log_scroll)
          .child(if log_count == 0 {
            div()
              .size_full()
              .min_h(px(150.0))
              .flex()
              .items_center()
              .justify_center()
              .text_size(px(12.0))
              .text_color(palette.text_placeholder)
              .child(m!(LogEmpty))
              .into_any_element()
          } else {
            div()
              .w_full()
              .flex()
              .flex_col()
              .gap_1()
              .pb_2()
              .children(self.logs.iter().enumerate().map(|(ix, line)| {
                let color = match line.tone {
                  LogTone::Stage => palette.accent,
                  LogTone::Step => palette.text,
                  LogTone::Warning => palette.warning,
                  LogTone::Success => palette.success,
                  LogTone::Error => palette.danger,
                };
                div()
                  .id(("log-row", ix))
                  .w_full()
                  .py_0p5()
                  .flex()
                  .flex_row()
                  .items_start()
                  .gap_2()
                  .text_size(px(11.5))
                  .line_height(px(18.0))
                  .child(
                    div()
                      .w(px(28.0))
                      .flex_shrink_0()
                      .font_weight(gpui::FontWeight::BOLD)
                      .text_color(color)
                      .child(line.prefix),
                  )
                  .child(
                    div()
                      .flex_1()
                      .min_w(px(0.0))
                      .text_color(color)
                      .child(line.text.clone()),
                  )
              }))
              .into_any_element()
          }),
      );

    div()
      .id("builder-right-scroll")
      .w(px(420.0))
      .h_full()
      .overflow_y_scroll()
      .track_scroll(&self.sidebar_scroll)
      .p_4()
      .bg(palette.panel_bg)
      .border_l_1()
      .border_color(palette.border)
      .flex()
      .flex_col()
      .gap_3()
      .child(control_card)
      .child(cli_card)
      .child(log_card)
  }

  /// 渲染产物逆向检查器页签（校验已打包 `.exe` 或 `.dwarfs` 的各段偏移、XXH3 摘要、PE 头与启动配置）
  fn render_inspector_tab(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
    let inspect_input = self.inspector_input.clone();

    let mut page = div()
      .id("inspector-scroll")
      .size_full()
      .overflow_y_scroll()
      .p_5()
      .flex()
      .flex_col()
      .gap_4()
      .child(
        section_card(palette)
          .child(section_header(icons::SEARCH, m!(InspectorTitle), palette))
          .child(field_label(m!(InspectorPathLabel), palette))
          .child(
            div()
              .flex()
              .flex_row()
              .gap_2()
              .child(div().flex_1().child(self.inspector_input.clone()))
              .child(
                render_secondary_btn(
                  "btn-browse-inspect",
                  Some(icons::FILE),
                  m!(BrowseFile),
                  palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                  this.browse_existing_path(
                    inspect_input.clone(),
                    true,
                    false,
                    Some(Self::trigger_inspect),
                    cx,
                  );
                })),
              )
              .child(
                div()
                  .id("btn-run-inspect")
                  .px_4()
                  .h(px(34.0))
                  .rounded_md()
                  .cursor_pointer()
                  .bg(palette.accent)
                  .hover(|s| s.bg(palette.accent_hover))
                  .flex()
                  .items_center()
                  .justify_center()
                  .text_size(px(12.5))
                  .font_weight(gpui::FontWeight::SEMIBOLD)
                  .text_color(palette.on_accent)
                  .on_click(cx.listener(|this, _, _, cx| this.trigger_inspect(cx)))
                  .child(m!(BtnInspectNow)),
              ),
          ),
      );

    if self.inspector_scanning {
      page = page.child(
        section_card(palette).child(
          div()
            .text_size(px(13.0))
            .text_color(palette.accent)
            .child(m!(InspectScanning)),
        ),
      );
      return page;
    }

    match &self.inspector_result {
      None => {
        page = page.child(
          section_card(palette).child(
            div()
              .py_6()
              .text_size(px(13.0))
              .text_color(palette.text_muted)
              .child(m!(InspectEmpty)),
          ),
        );
      }
      Some(Err(err)) => {
        page = page.child(
          section_card(palette).border_color(palette.danger).child(
            div()
              .text_size(px(13.0))
              .text_color(palette.danger)
              .child(err.to_string()),
          ),
        );
      }
      Some(Ok(ArtifactInspection::StandaloneDwarfs { file_size, summary })) => {
        page = page.child(
          section_card(palette)
            .child(
              div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                  div()
                    .text_size(px(14.0))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(palette.accent)
                    .child(m!(InspectKindDwarfs)),
                )
                .child(
                  div()
                    .text_size(px(12.5))
                    .text_color(palette.text_muted)
                    .child(m!(InspectTotalSize, show_length(*file_size))),
                ),
            )
            .child(div().text_size(px(12.5)).text_color(palette.text).child(m!(
              SourceStatsDwarfs,
              summary.file_count,
              summary.dir_count,
              show_length(*file_size),
              show_length(summary.logical_bytes)
            ))),
        );
      }
      Some(Ok(ArtifactInspection::PackagedExe { file_size, detail })) => {
        let lp = &detail.launcher_payload;
        let subsys_str = if detail.subsystem == SUBSYSTEM_WINDOWS_CUI {
          m!(InspectSubsystemCui)
        } else {
          m!(InspectSubsystemGui)
        };
        let uac_str = if detail.requires_admin {
          m!(InspectAdminYes)
        } else {
          m!(InspectAdminNo)
        };
        let writable_str = match lp.exe_writable {
          WritableType::None => m!(WriteNoneTitle),
          WritableType::Save => m!(WriteSaveTitle),
          WritableType::Temp => m!(WriteTempTitle),
          WritableType::Memory => m!(WriteMemTitle),
        };
        let args_joined = if lp.exe_args.is_empty() {
          "—".to_string()
        } else {
          lp.exe_args
            .iter()
            .map(|a| format!("{a:?}"))
            .collect::<Vec<_>>()
            .join("  ")
        };
        let flags_str = format!(
          "external={}, console={}, single_instance={}, started_time={}s",
          lp.exe_external, lp.exe_console, lp.exe_single_instance, lp.exe_started_time
        );

        let mut exe_card = section_card(palette)
          .child(
            div()
              .flex()
              .flex_row()
              .items_center()
              .justify_between()
              .child(
                div()
                  .flex()
                  .flex_col()
                  .gap_0p5()
                  .child(
                    div()
                      .text_size(px(14.5))
                      .font_weight(gpui::FontWeight::BOLD)
                      .text_color(palette.success)
                      .child(m!(InspectKindExe)),
                  )
                  .child(
                    div()
                      .text_size(px(12.0))
                      .text_color(palette.text_muted)
                      .child(m!(InspectTotalSize, show_length(*file_size))),
                  ),
              )
              .child(
                render_secondary_btn(
                  "btn-load-into-builder",
                  Some(icons::PLAY),
                  m!(BtnLoadIntoBuilder),
                  palette,
                )
                .on_click(cx.listener(|this, _, _, cx| this.load_inspected_into_builder(cx))),
              ),
          )
          .child(
            // 两段 XXH3 完整性校验卡片
            div()
              .flex()
              .flex_row()
              .gap_3()
              .child(render_segment_check_box(
                m!(InspectDependSeg),
                detail.depend_check.offset,
                detail.depend_check.length,
                detail.depend_check.expected_hash,
                detail.depend_check.hash_valid,
                true,
                palette,
              ))
              .child(render_segment_check_box(
                m!(InspectImageSeg),
                detail.image_check.offset,
                detail.image_check.length,
                detail.image_check.expected_hash,
                detail.image_check.hash_valid,
                false,
                palette,
              )),
          )
          .child(
            // 启动配置明细表
            div()
              .p_3()
              .rounded_md()
              .bg(palette.subtle_bg)
              .border_1()
              .border_color(palette.border)
              .flex()
              .flex_col()
              .gap_2()
              .child(kv_row(m!(InspectFieldSubsystem), subsys_str, palette))
              .child(kv_row(m!(InspectFieldUac), uac_str, palette))
              .child(kv_row(m!(InspectFieldExe), &lp.exe_path, palette))
              .child(kv_row(m!(InspectFieldArgs), &args_joined, palette))
              .child(kv_row(
                m!(InspectFieldWorkdir),
                lp.exe_workdir.as_deref().unwrap_or("—"),
                palette,
              ))
              .child(kv_row(m!(InspectFieldMode), &flags_str, palette))
              .child(kv_row(m!(InspectFieldWritable), writable_str, palette)),
          );

        if let Some(summary) = &detail.image_summary {
          exe_card = exe_card.child(
            div()
              .px_3()
              .py_2()
              .rounded_md()
              .bg(palette.accent_soft)
              .border_1()
              .border_color(palette.accent)
              .text_size(px(12.0))
              .text_color(palette.accent)
              .child(m!(
                SourceStatsDwarfs,
                summary.file_count,
                summary.dir_count,
                show_length(detail.image_check.length),
                show_length(summary.logical_bytes)
              )),
          );
        }

        if !detail.version_strings.is_empty() {
          exe_card = exe_card.child(
            div()
              .p_3()
              .rounded_md()
              .bg(palette.subtle_bg)
              .border_1()
              .border_color(palette.border)
              .flex()
              .flex_col()
              .gap_1p5()
              .child(field_label(m!(InspectVerTable), palette))
              .children(
                detail
                  .version_strings
                  .iter()
                  .map(|(k, v)| kv_row(k, v, palette)),
              ),
          );
        }

        page = page.child(exe_card);
      }
    }

    page
  }

  /// 渲染带标题与辅助描述的通用开关行
  fn render_toggle_row(
    &self,
    id: &'static str,
    checked: bool,
    title: &'static str,
    description: &'static str,
    palette: Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
  ) -> impl IntoElement {
    div()
      .id(id)
      .px_3()
      .py_2()
      .rounded_md()
      .cursor_pointer()
      .border_1()
      .border_color(if checked {
        palette.accent
      } else {
        palette.border
      })
      .bg(if checked {
        palette.accent_soft
      } else {
        palette.subtle_bg
      })
      .hover(|s| if checked { s } else { s.bg(palette.hover_bg) })
      .flex()
      .flex_row()
      .items_center()
      .justify_between()
      .gap_3()
      .on_click(on_click)
      .child(
        div()
          .flex_1()
          .flex()
          .flex_col()
          .gap_0p5()
          .child(
            div()
              .text_size(px(12.5))
              .font_weight(gpui::FontWeight::MEDIUM)
              .text_color(palette.text)
              .child(title),
          )
          .child(
            div()
              .text_size(px(11.5))
              .text_color(palette.text_muted)
              .child(description),
          ),
      )
      .child(render_check_indicator(checked, palette))
  }

  /// 渲染紧凑型单行复选框
  fn render_checkbox(
    &self,
    id: &'static str,
    checked: bool,
    label: &'static str,
    palette: Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
  ) -> impl IntoElement {
    div()
      .id(id)
      .cursor_pointer()
      .flex()
      .flex_row()
      .items_center()
      .gap_1p5()
      .on_click(on_click)
      .child(render_check_indicator(checked, palette))
      .child(
        div()
          .text_size(px(12.0))
          .text_color(palette.text)
          .child(label),
      )
  }
}

impl Render for WinAppImgGui {
  fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = Palette::for_mode(self.theme);
    let show_carrier_panel =
      self.override_carrier || matches!(self.detected_carrier, DetectedCarrier::Missing);

    let main_body = match self.tab {
      WorkspaceTab::Builder => div()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .flex()
        .flex_row()
        .child(
          div()
            .id("builder-left-scroll")
            .flex_1()
            .h_full()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .when(show_carrier_panel, |el| {
              el.child(self.render_carrier_card(palette, cx))
            })
            .child(self.render_source_section(palette, cx))
            .child(self.render_launch_section(palette, cx))
            .child(self.render_image_section(palette, cx))
            .child(self.render_pe_section(palette, cx)),
        )
        .child(self.render_right_sidebar(palette, cx))
        .into_any_element(),
      WorkspaceTab::Inspector => div()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .child(self.render_inspector_tab(palette, cx))
        .into_any_element(),
    };

    div()
      .id("win-appimg-root")
      .key_context("WinAppImgRoot")
      .track_focus(&self.focus_handle)
      .size_full()
      .bg(palette.app_bg)
      .text_color(palette.text)
      .flex()
      .flex_col()
      .on_action(cx.listener(|this, _: &StartBuildShortcut, _, cx| {
        if this.tab == WorkspaceTab::Builder {
          this.start_build(cx);
        }
      }))
      .on_action(cx.listener(|this, _: &CancelBuildShortcut, _, cx| {
        this.request_cancel_build(cx);
      }))
      .drag_over::<ExternalPaths>(move |style, _, _, _| {
        style.border_2().border_color(palette.accent)
      })
      .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
        this.handle_external_drop(paths, cx);
      }))
      .child(self.render_top_bar(palette, cx))
      .child(main_body)
  }
}

/// 渲染标准分组卡片外框
fn section_card(palette: Palette) -> gpui::Div {
  div()
    .w_full()
    .p_4()
    .rounded_lg()
    .bg(palette.card_bg)
    .border_1()
    .border_color(palette.border)
    .flex()
    .flex_col()
    .gap_3()
}

/// 渲染分组卡片标题行（带矢量图标）
fn section_header(icon_path: &'static str, title: &'static str, palette: Palette) -> gpui::Div {
  div()
    .flex()
    .flex_row()
    .items_center()
    .gap_2()
    .child(
      svg()
        .path(icon_path)
        .size(px(16.0))
        .text_color(palette.accent),
    )
    .child(
      div()
        .text_size(px(14.0))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(palette.text)
        .child(title),
    )
}

/// 渲染表单项上方标签
fn field_label(label: &str, palette: Palette) -> gpui::Div {
  div()
    .text_size(px(12.0))
    .font_weight(gpui::FontWeight::MEDIUM)
    .text_color(palette.text_muted)
    .child(label.to_string())
}

/// 渲染次级操作按钮
fn render_secondary_btn(
  id: impl Into<gpui::ElementId>,
  icon_path: Option<&'static str>,
  label: &str,
  palette: Palette,
) -> gpui::Stateful<gpui::Div> {
  div()
    .id(id)
    .h(px(34.0))
    .px_2p5()
    .rounded_md()
    .cursor_pointer()
    .border_1()
    .border_color(palette.border)
    .bg(palette.subtle_bg)
    .hover(|s| s.bg(palette.hover_bg))
    .flex()
    .flex_row()
    .items_center()
    .justify_center()
    .gap_1p5()
    .text_size(px(12.0))
    .text_color(palette.text)
    .when_some(icon_path, |el, ic| {
      el.child(svg().path(ic).size(px(13.5)).text_color(palette.text_muted))
    })
    .when(!label.is_empty(), |el| el.child(label.to_string()))
}

/// 渲染复选框勾号方格指示器
fn render_check_indicator(checked: bool, palette: Palette) -> gpui::Div {
  div()
    .size(px(18.0))
    .rounded_sm()
    .border_1()
    .border_color(if checked {
      palette.accent
    } else {
      palette.border
    })
    .bg(if checked {
      palette.accent
    } else {
      palette.input_bg
    })
    .flex()
    .items_center()
    .justify_center()
    .when(checked, |el| {
      el.child(
        svg()
          .path(icons::CHECK)
          .size(px(12.0))
          .text_color(palette.on_accent),
      )
    })
}

/// 渲染产物检查器中的单个数据段校验卡片
fn render_segment_check_box(
  title: &'static str,
  offset: u64,
  length: u64,
  hash: u64,
  valid: bool,
  allow_omitted: bool,
  palette: Palette,
) -> gpui::Div {
  let omitted = allow_omitted && length == 0;
  let (badge, fg, bg): (String, Hsla, Hsla) = if omitted {
    (
      m!(InspectSegOmitted).to_string(),
      palette.text_muted,
      palette.subtle_bg,
    )
  } else if valid {
    (
      m!(InspectHashOk).to_string(),
      palette.success,
      palette.success_soft,
    )
  } else {
    (
      m!(InspectHashBad).to_string(),
      palette.danger,
      palette.danger_soft,
    )
  };

  div()
    .flex_1()
    .p_3()
    .rounded_md()
    .bg(bg)
    .border_1()
    .border_color(fg)
    .flex()
    .flex_col()
    .gap_1()
    .child(
      div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
          div()
            .text_size(px(12.5))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(palette.text)
            .child(title),
        )
        .child(
          div()
            .text_size(px(11.5))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(fg)
            .child(badge),
        ),
    )
    .when(!omitted, |el| {
      el.child(
        div()
          .text_size(px(11.5))
          .text_color(palette.text_muted)
          .child(m!(InspectSegDetail, offset, show_length(length), hash)),
      )
    })
}

/// 渲染检查器中的单行键值属性
fn kv_row(key: &str, value: &str, palette: Palette) -> gpui::Div {
  div()
    .flex()
    .flex_row()
    .items_baseline()
    .gap_3()
    .text_size(px(12.0))
    .child(
      div()
        .w(px(170.0))
        .text_color(palette.text_muted)
        .child(key.to_string()),
    )
    .child(
      div()
        .flex_1()
        .text_color(palette.text)
        .child(value.to_string()),
    )
}

/// 对 [`PackOptions`] 与载体可用性执行纯函数预检，便于无窗口环境下直接单元测试全部校验分支
fn evaluate_preflight(opts: &PackOptions, carrier_ready: bool) -> PreflightValidation {
  let mut errors = Vec::new();
  let mut warnings = Vec::new();

  if !carrier_ready {
    errors.push(m!(ErrMissingCarrier).to_string());
  }

  let src_exists = !opts.source.as_os_str().is_empty() && opts.source.exists();
  if !src_exists {
    errors.push(m!(ErrMissingSource).to_string());
  }

  if opts.output.as_os_str().is_empty() {
    errors.push(m!(ErrMissingOutput).to_string());
  }

  if let Some(cmd) = opts.command.first() {
    if cmd.is_empty() {
      errors.push(m!(ErrMissingCmd).to_string());
    } else {
      let cmd_path = Path::new(cmd);
      if cmd_path.is_absolute() {
        warnings.push(m!(WarnAbsCmd).to_string());
      }
      if src_exists && opts.source.is_dir() && !opts.external {
        let in_source =
          (!cmd_path.is_absolute() && opts.source.join(cmd_path).exists()) || cmd_path.exists();
        if !in_source {
          errors.push(m!(ErrCmdNotInSource).to_string());
        }
      }
    }
  } else {
    errors.push(m!(ErrMissingCmd).to_string());
  }

  if let Some(wd) = &opts.workdir
    && wd.is_absolute()
  {
    warnings.push(m!(WarnAbsWorkdir).to_string());
  }

  if let Some(icon) = &opts.set_icon
    && !icon.is_file()
  {
    errors.push(m!(ErrMissingIcon).to_string());
  }

  if let Some(manifest) = &opts.set_manifest
    && !manifest.is_file()
  {
    errors.push(m!(ErrMissingManifest).to_string());
  }

  if opts
    .set_info
    .iter()
    .any(|(k, _)| k.is_empty() || k.contains('='))
  {
    errors.push(m!(ErrInvalidInfoKey).to_string());
  }

  let (min_lvl, max_lvl) = compress_level_bounds(opts.use_mkdwarfs);
  if !(min_lvl..=max_lvl).contains(&opts.compress_level) {
    errors.push(m!(
      ErrInvalidCompressLevel,
      opts.compress_level,
      min_lvl,
      max_lvl
    ));
  } else if !opts.source.is_file()
    && opts.use_mkdwarfs
    && opts.compress_level >= MKDWARFS_LZMA_WARN_LEVEL
  {
    warnings.push(m!(WarnPreflightMkdwarfsLzma, opts.compress_level));
  }

  PreflightValidation { errors, warnings }
}

/// 切换 `--use-mkdwarfs` 开关时自动同步压缩等级默认值与上限
///
/// - 开启 `mkdwarfs` 时：若当前处于内置默认等级 `22` 或超出 `1..=9`，自动切换为 `mkdwarfs` 默认等级 `7`；
/// - 关闭 `mkdwarfs` 时：若当前处于 `mkdwarfs` 默认等级 `7` 或超出 `1..=22`，自动恢复为内置默认等级 `22`。
fn switch_mkdwarfs_compress_level(current_level: i32, next_use_mkdwarfs: bool) -> i32 {
  if next_use_mkdwarfs {
    if current_level == DEFAULT_COMPRESS_LEVEL
      || !(MKDWARFS_MIN_COMPRESS_LEVEL..=MKDWARFS_MAX_COMPRESS_LEVEL).contains(&current_level)
    {
      MKDWARFS_DEFAULT_COMPRESS_LEVEL
    } else {
      current_level
    }
  } else if current_level == MKDWARFS_DEFAULT_COMPRESS_LEVEL
    || !((compress_level_bounds(false).0)..=(compress_level_bounds(false).1))
      .contains(&current_level)
  {
    DEFAULT_COMPRESS_LEVEL
  } else {
    current_level
  }
}

/// 根据源目录或源 `.dwarfs` 文件名自动推导默认输出 `.exe` 路径
fn suggest_output_from_source(source: &Path) -> Option<String> {
  let stem = if source.is_dir() {
    source.file_name()?
  } else {
    source.file_stem()?
  };
  let stem_str = stem.to_string_lossy();
  if stem_str.is_empty() {
    return None;
  }
  let parent = source.parent().unwrap_or_else(|| Path::new("."));
  let out = if parent.as_os_str().is_empty() {
    PathBuf::from(format!("{stem_str}.exe"))
  } else {
    parent.join(format!("{stem_str}.exe"))
  };
  Some(out.to_string_lossy().to_string())
}

/// 计算“另存为”文件对话框的起始目录与推荐文件名
fn resolve_save_dialog_defaults(current_out: &str, current_src: &str) -> (PathBuf, String) {
  if !current_out.is_empty() {
    let p = ensure_exe_extension(PathBuf::from(current_out));
    let dir = p
      .parent()
      .filter(|d| !d.as_os_str().is_empty() && d.is_dir())
      .map(Path::to_path_buf)
      .or_else(|| std::env::current_dir().ok())
      .unwrap_or_else(|| PathBuf::from("."));
    let name = p
      .file_name()
      .map(|n| n.to_string_lossy().to_string())
      .unwrap_or_else(|| "App.exe".to_string());
    return (dir, name);
  }

  if !current_src.is_empty()
    && let Some(suggested) = suggest_output_from_source(Path::new(current_src))
  {
    return resolve_save_dialog_defaults(&suggested, "");
  }

  let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
  (cwd, "App.exe".to_string())
}

/// 启动 GPUI 跨平台硬件加速桌面窗口
fn main() {
  init_lang();

  application()
    .with_assets(EmbeddedAssets)
    .run(|cx: &mut App| {
      bind_input_keys(cx);
      cx.bind_keys([
        KeyBinding::new("ctrl-enter", StartBuildShortcut, Some("WinAppImgRoot")),
        KeyBinding::new("cmd-enter", StartBuildShortcut, Some("WinAppImgRoot")),
        KeyBinding::new("escape", CancelBuildShortcut, Some("WinAppImgRoot")),
        KeyBinding::new("ctrl-q", QuitApp, None),
        KeyBinding::new("cmd-q", QuitApp, None),
      ]);
      cx.on_action(|_: &QuitApp, cx| cx.quit());
      cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
          cx.quit();
        }
      })
      .detach();

      let bounds = Bounds::centered(None, size(px(1260.0), px(840.0)), cx);
      let title: SharedString = m!(AppWindowTitle, env!("CARGO_PKG_VERSION")).into();

      cx.open_window(
        WindowOptions {
          window_bounds: Some(WindowBounds::Windowed(bounds)),
          window_min_size: Some(size(px(960.0), px(640.0))),
          titlebar: Some(TitlebarOptions {
            title: Some(title),
            appears_transparent: false,
            traffic_light_position: None,
          }),
          app_id: Some("io.github.trsso.win-appimg".to_string()),
          ..WindowOptions::default()
        },
        |window, cx| {
          cx.new(|cx| {
            let gui = WinAppImgGui::new(cx);
            window.focus(&gui.focus_handle, cx);
            gui
          })
        },
      )
      .detach_and_log_err(cx);

      cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;
  use tempfile::tempdir;

  #[test]
  fn evaluate_preflight_catches_missing_required_fields_and_carrier() {
    let opts = PackOptions::default();
    let res = evaluate_preflight(&opts, false);
    // 载体缺失、源缺失、输出为空、命令为空均应被一次性检出
    assert_eq!(res.errors.len(), 4);
  }

  #[test]
  fn evaluate_preflight_verifies_command_inside_source_unless_external() {
    let dir = tempdir().unwrap();
    let app_dir = dir.path().join("myapp");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("main.exe"), b"stub").unwrap();

    let mut opts = PackOptions {
      source: app_dir,
      output: dir.path().join("out.exe"),
      command: vec!["missing.exe".to_string()],
      ..PackOptions::default()
    };

    // 非外部程序模式下，源目录里不存在 missing.exe 时必须阻止打包
    assert!(!evaluate_preflight(&opts, true).errors.is_empty());

    // 开启 `-e/--external` 后允许启动外部程序（例如系统 cmd.exe）
    opts.external = true;
    assert!(evaluate_preflight(&opts, true).errors.is_empty());

    // 关闭 `-e` 但指定真实存在的 main.exe 时应完全通过校验
    opts.external = false;
    opts.command = vec!["main.exe".to_string()];
    assert!(evaluate_preflight(&opts, true).errors.is_empty());
  }

  #[test]
  fn evaluate_preflight_warns_on_absolute_workdir_without_blocking() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("app.exe"), b"stub").unwrap();
    let abs_wd = dir.path().to_path_buf();

    let opts = PackOptions {
      source: dir.path().to_path_buf(),
      output: dir.path().join("dist.exe"),
      command: vec!["app.exe".to_string()],
      workdir: Some(abs_wd),
      ..PackOptions::default()
    };

    let res = evaluate_preflight(&opts, true);
    // 绝对工作目录属于可移植性提示（对应 CLI `!->`），不应阻止用户正常打包
    assert!(res.errors.is_empty());
    assert_eq!(res.warnings.len(), 1);
  }

  #[test]
  fn suggest_output_from_source_derives_sibling_exe_for_dir_and_dwarfs() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("PortableApp");
    fs::create_dir_all(&sub).unwrap();
    assert_eq!(
      suggest_output_from_source(&sub).unwrap(),
      dir.path().join("PortableApp.exe").to_string_lossy()
    );

    let archive = dir.path().join("bundle.dwarfs");
    fs::write(&archive, b"dwarfs").unwrap();
    assert_eq!(
      suggest_output_from_source(&archive).unwrap(),
      dir.path().join("bundle.exe").to_string_lossy()
    );
  }

  #[test]
  fn switch_mkdwarfs_compress_level_syncs_defaults_and_clamps_range() {
    // 从内置默认 22 或高压 15 开启 --use-mkdwarfs 时自动切换到默认推荐等级 7
    assert_eq!(switch_mkdwarfs_compress_level(22, true), 7);
    assert_eq!(switch_mkdwarfs_compress_level(15, true), 7);
    // 用户先前显式选了 1..=9 内的非 22 等级（如 6）则原样保留
    assert_eq!(switch_mkdwarfs_compress_level(6, true), 6);

    // 从 mkdwarfs 默认 7 切回内置打包器时自动恢复默认 22，自定义等级（如 3）则保留
    assert_eq!(switch_mkdwarfs_compress_level(7, false), 22);
    assert_eq!(switch_mkdwarfs_compress_level(3, false), 3);
  }

  #[test]
  fn evaluate_preflight_validates_mkdwarfs_bounds_and_warns_on_lzma_levels() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("app.exe"), b"stub").unwrap();

    let mut opts = PackOptions {
      source: dir.path().to_path_buf(),
      output: dir.path().join("dist.exe"),
      command: vec!["app.exe".to_string()],
      use_mkdwarfs: true,
      compress_level: 7,
      ..PackOptions::default()
    };

    // mkdwarfs 默认等级 7：无错误且无警告
    let ok_7 = evaluate_preflight(&opts, true);
    assert!(ok_7.errors.is_empty());
    assert!(ok_7.warnings.is_empty());

    // mkdwarfs 等级 8 与 9：允许继续构建，但必须给出 LZMA 破坏兼容模式的非阻塞警告
    for lvl in [8, 9] {
      opts.compress_level = lvl;
      let warn_res = evaluate_preflight(&opts, true);
      assert!(warn_res.errors.is_empty());
      assert_eq!(warn_res.warnings.len(), 1);
      assert!(warn_res.warnings[0].contains("LZMA"));
    }

    // mkdwarfs 等级 10 超出 1..=9：必须作为阻塞错误拦截
    opts.compress_level = 10;
    let err_10 = evaluate_preflight(&opts, true);
    assert_eq!(err_10.errors.len(), 1);
    assert!(err_10.errors[0].contains("1..=9"));
  }
}
