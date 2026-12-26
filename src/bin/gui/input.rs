use std::ops::Range;

use gpui::{
  App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
  EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId,
  MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine,
  SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, point,
  prelude::*, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use super::theme::{Palette, ThemeMode};

actions!(
  win_appimg_input,
  [
    Backspace,
    Delete,
    Left,
    Right,
    SelectLeft,
    SelectRight,
    SelectAll,
    Home,
    End,
    Paste,
    Cut,
    Copy,
    Submit,
  ]
);

/// 文本输入框内容变更事件，供父级视图通过 `cx.subscribe` 响应联动校验或自动扫描
#[derive(Clone, Debug)]
pub struct InputChanged;

/// 输入框回车提交事件
#[derive(Clone, Copy, Debug)]
pub struct InputSubmitted;

/// 纯数据结构化的单行文本编辑缓冲区，统一处理 UTF-8 / UTF-16 索引映射、字素簇移动与 IME 预编辑区间
#[derive(Clone, Debug, Default)]
pub struct TextBuffer {
  /// 当前 UTF-8 文本内容
  pub content: String,
  /// UTF-8 字节选区范围
  pub selected_range: Range<usize>,
  /// 选区光标是否位于 `selected_range.start`
  pub selection_reversed: bool,
  /// 输入法（IME）正在组合的预编辑 UTF-8 字节范围
  pub marked_range: Option<Range<usize>>,
}

impl TextBuffer {
  /// 使用初始字符串构造缓冲区，光标默认置于末尾
  pub fn new(initial: impl Into<String>) -> Self {
    let clean = sanitize_single_line(&initial.into());
    let end = clean.len();
    Self {
      content: clean,
      selected_range: end..end,
      selection_reversed: false,
      marked_range: None,
    }
  }

  /// 直接替换整段内容并将光标置于末尾
  pub fn set_text(&mut self, text: impl Into<String>) {
    let clean = sanitize_single_line(&text.into());
    let end = clean.len();
    self.content = clean;
    self.selected_range = end..end;
    self.selection_reversed = false;
    self.marked_range = None;
  }

  /// 当前活动光标所在的 UTF-8 字节偏移
  pub fn cursor_offset(&self) -> usize {
    if self.selection_reversed {
      self.selected_range.start
    } else {
      self.selected_range.end
    }
  }

  /// 将光标移动到指定 UTF-8 字节位置并取消选区
  pub fn move_to(&mut self, offset: usize) {
    let clamped = self.clamp_char_boundary(offset);
    self.selected_range = clamped..clamped;
    self.selection_reversed = false;
  }

  /// 从当前锚点扩展或收缩选区到 `offset`
  pub fn select_to(&mut self, offset: usize) {
    let offset = self.clamp_char_boundary(offset);
    if self.selection_reversed {
      self.selected_range.start = offset;
    } else {
      self.selected_range.end = offset;
    }
    if self.selected_range.end < self.selected_range.start {
      self.selection_reversed = !self.selection_reversed;
      self.selected_range = self.selected_range.end..self.selected_range.start;
    }
  }

  /// 全选当前所有文本
  pub fn select_all(&mut self) {
    self.selected_range = 0..self.content.len();
    self.selection_reversed = false;
  }

  /// 查找 `offset` 左侧相邻的扩展字素簇边界
  pub fn previous_boundary(&self, offset: usize) -> usize {
    self
      .content
      .grapheme_indices(true)
      .rev()
      .find_map(|(idx, _)| (idx < offset).then_some(idx))
      .unwrap_or(0)
  }

  /// 查找 `offset` 右侧相邻的扩展字素簇边界
  pub fn next_boundary(&self, offset: usize) -> usize {
    self
      .content
      .grapheme_indices(true)
      .find_map(|(idx, _)| (idx > offset).then_some(idx))
      .unwrap_or(self.content.len())
  }

  /// UTF-16 码元偏移转 UTF-8 字节偏移
  pub fn offset_from_utf16(&self, offset_utf16: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in self.content.chars() {
      if utf16_count >= offset_utf16 {
        break;
      }
      utf16_count += ch.len_utf16();
      utf8_offset += ch.len_utf8();
    }
    utf8_offset
  }

  /// UTF-8 字节偏移转 UTF-16 码元偏移
  pub fn offset_to_utf16(&self, offset_utf8: usize) -> usize {
    let mut utf16_offset = 0;
    let mut utf8_count = 0;
    for ch in self.content.chars() {
      if utf8_count >= offset_utf8 {
        break;
      }
      utf8_count += ch.len_utf8();
      utf16_offset += ch.len_utf16();
    }
    utf16_offset
  }

  /// UTF-8 范围转 UTF-16 范围
  pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
    self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
  }

  /// UTF-16 范围转 UTF-8 范围
  pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
    self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
  }

  /// 按平台输入法传入的可选 UTF-16 区间替换文本并清除预编辑标记
  pub fn replace_text_in_range(&mut self, range_utf16: Option<Range<usize>>, new_text: &str) {
    let clean = sanitize_single_line(new_text);
    let range = range_utf16
      .as_ref()
      .map(|r| self.range_from_utf16(r))
      .or_else(|| self.marked_range.clone())
      .unwrap_or_else(|| self.selected_range.clone());

    let mut updated =
      String::with_capacity(self.content.len() - (range.end - range.start) + clean.len());
    updated.push_str(&self.content[..range.start]);
    updated.push_str(&clean);
    updated.push_str(&self.content[range.end..]);

    let cursor = range.start + clean.len();
    self.content = updated;
    self.selected_range = cursor..cursor;
    self.selection_reversed = false;
    self.marked_range = None;
  }

  /// 按平台输入法传入的 UTF-16 区间替换并保留 IME 预编辑下划线标记
  pub fn replace_and_mark_text_in_range(
    &mut self,
    range_utf16: Option<Range<usize>>,
    new_text: &str,
    new_selected_utf16: Option<Range<usize>>,
  ) {
    let clean = sanitize_single_line(new_text);
    let range = range_utf16
      .as_ref()
      .map(|r| self.range_from_utf16(r))
      .or_else(|| self.marked_range.clone())
      .unwrap_or_else(|| self.selected_range.clone());

    let mut updated =
      String::with_capacity(self.content.len() - (range.end - range.start) + clean.len());
    updated.push_str(&self.content[..range.start]);
    updated.push_str(&clean);
    updated.push_str(&self.content[range.end..]);
    self.content = updated;

    if !clean.is_empty() {
      self.marked_range = Some(range.start..range.start + clean.len());
    } else {
      self.marked_range = None;
    }

    let insert_start_utf16 = self.offset_to_utf16(range.start);
    let inserted_len_utf16 = clean.encode_utf16().count();
    self.selected_range = new_selected_utf16
      .map(|sel| {
        self.range_from_utf16(
          &(insert_start_utf16 + sel.start.min(inserted_len_utf16)
            ..insert_start_utf16 + sel.end.min(inserted_len_utf16)),
        )
      })
      .unwrap_or_else(|| (range.start + clean.len())..(range.start + clean.len()));
    self.selection_reversed = false;
  }

  /// 将任意字节索引收敛到合法的 UTF-8 字符边界
  fn clamp_char_boundary(&self, offset: usize) -> usize {
    let mut pos = offset.min(self.content.len());
    while pos > 0 && !self.content.is_char_boundary(pos) {
      pos -= 1;
    }
    pos
  }
}

/// 过滤单行输入框中的换行符，防止剪贴板多行文本破坏单行路径或参数布局
fn sanitize_single_line(raw: &str) -> String {
  if !raw.contains(['\r', '\n']) {
    return raw.to_string();
  }
  raw.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// 注册跨平台文本编辑快捷键（同时绑定 Windows/Linux 的 `ctrl-*` 与 macOS 的 `cmd-*`）
pub fn bind_input_keys(cx: &mut App) {
  cx.bind_keys([
    KeyBinding::new("backspace", Backspace, Some("WinAppImgInput")),
    KeyBinding::new("delete", Delete, Some("WinAppImgInput")),
    KeyBinding::new("left", Left, Some("WinAppImgInput")),
    KeyBinding::new("right", Right, Some("WinAppImgInput")),
    KeyBinding::new("shift-left", SelectLeft, Some("WinAppImgInput")),
    KeyBinding::new("shift-right", SelectRight, Some("WinAppImgInput")),
    KeyBinding::new("home", Home, Some("WinAppImgInput")),
    KeyBinding::new("end", End, Some("WinAppImgInput")),
    KeyBinding::new("enter", Submit, Some("WinAppImgInput")),
    KeyBinding::new("ctrl-a", SelectAll, Some("WinAppImgInput")),
    KeyBinding::new("ctrl-c", Copy, Some("WinAppImgInput")),
    KeyBinding::new("ctrl-v", Paste, Some("WinAppImgInput")),
    KeyBinding::new("ctrl-x", Cut, Some("WinAppImgInput")),
    KeyBinding::new("cmd-a", SelectAll, Some("WinAppImgInput")),
    KeyBinding::new("cmd-c", Copy, Some("WinAppImgInput")),
    KeyBinding::new("cmd-v", Paste, Some("WinAppImgInput")),
    KeyBinding::new("cmd-x", Cut, Some("WinAppImgInput")),
  ]);
}

/// 支持中日韩 IME 组合输入、横向自动滚动、鼠标拖拽选区与主题切换的高性能单行输入组件
pub struct TextInput {
  focus_handle: FocusHandle,
  buffer: TextBuffer,
  placeholder: SharedString,
  theme: ThemeMode,
  disabled: bool,
  last_layout: Option<ShapedLine>,
  last_bounds: Option<Bounds<Pixels>>,
  scroll_x: Pixels,
  is_selecting: bool,
}

impl EventEmitter<InputChanged> for TextInput {}
impl EventEmitter<InputSubmitted> for TextInput {}

impl TextInput {
  /// 创建新的单行文本输入实体
  pub fn new(
    cx: &mut Context<Self>,
    initial: impl Into<String>,
    placeholder: impl Into<SharedString>,
    theme: ThemeMode,
  ) -> Self {
    Self {
      focus_handle: cx.focus_handle(),
      buffer: TextBuffer::new(initial),
      placeholder: placeholder.into(),
      theme,
      disabled: false,
      last_layout: None,
      last_bounds: None,
      scroll_x: px(0.0),
      is_selecting: false,
    }
  }

  /// 读取当前文本内容切片
  pub fn text(&self) -> &str {
    &self.buffer.content
  }

  /// 读取去除首尾空白后的文本切片
  pub fn trimmed(&self) -> &str {
    self.buffer.content.trim()
  }

  /// 代码主动写入文本并触发 [`InputChanged`] 事件
  pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
    self.buffer.set_text(text);
    self.scroll_x = px(0.0);
    cx.emit(InputChanged);
    cx.notify();
  }

  /// 更新占位提示文案（用于运行时中英文热切换）
  pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) {
    self.placeholder = placeholder.into();
    cx.notify();
  }

  /// 同步当前亮/暗主题
  pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
    if self.theme != theme {
      self.theme = theme;
      cx.notify();
    }
  }

  /// 设置只读禁用状态（打包执行期间锁定输入）
  pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
    if self.disabled != disabled {
      self.disabled = disabled;
      self.is_selecting = false;
      cx.notify();
    }
  }

  fn emit_change(&mut self, window: &Window, cx: &mut Context<Self>) {
    window.notify_text_input_changed(&self.focus_handle);
    cx.emit(InputChanged);
    cx.notify();
  }

  fn notify_selection(&mut self, window: &Window, cx: &mut Context<Self>) {
    window.notify_text_selection_changed(&self.focus_handle);
    cx.notify();
  }

  fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
    if self.buffer.selected_range.is_empty() {
      let prev = self.buffer.previous_boundary(self.buffer.cursor_offset());
      self.buffer.move_to(prev);
    } else {
      self.buffer.move_to(self.buffer.selected_range.start);
    }
    self.notify_selection(window, cx);
  }

  fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
    if self.buffer.selected_range.is_empty() {
      let next = self.buffer.next_boundary(self.buffer.selected_range.end);
      self.buffer.move_to(next);
    } else {
      self.buffer.move_to(self.buffer.selected_range.end);
    }
    self.notify_selection(window, cx);
  }

  fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
    let prev = self.buffer.previous_boundary(self.buffer.cursor_offset());
    self.buffer.select_to(prev);
    self.notify_selection(window, cx);
  }

  fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
    let next = self.buffer.next_boundary(self.buffer.cursor_offset());
    self.buffer.select_to(next);
    self.notify_selection(window, cx);
  }

  fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
    self.buffer.select_all();
    self.notify_selection(window, cx);
  }

  fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
    self.buffer.move_to(0);
    self.notify_selection(window, cx);
  }

  fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
    let end = self.buffer.content.len();
    self.buffer.move_to(end);
    self.notify_selection(window, cx);
  }

  fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
    if self.disabled {
      return;
    }
    if self.buffer.selected_range.is_empty() {
      let cur = self.buffer.cursor_offset();
      let prev = self.buffer.previous_boundary(cur);
      if cur == prev {
        return;
      }
      self.buffer.select_to(prev);
    }
    self.buffer.replace_text_in_range(None, "");
    self.emit_change(window, cx);
  }

  fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
    if self.disabled {
      return;
    }
    if self.buffer.selected_range.is_empty() {
      let cur = self.buffer.cursor_offset();
      let next = self.buffer.next_boundary(cur);
      if cur == next {
        return;
      }
      self.buffer.select_to(next);
    }
    self.buffer.replace_text_in_range(None, "");
    self.emit_change(window, cx);
  }

  fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
    if self.disabled {
      return;
    }
    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
      self.buffer.replace_text_in_range(None, &text);
      self.emit_change(window, cx);
    }
  }

  fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
    if !self.buffer.selected_range.is_empty() {
      let slice = self.buffer.content[self.buffer.selected_range.clone()].to_string();
      cx.write_to_clipboard(ClipboardItem::new_string(slice));
    }
  }

  fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
    if self.disabled || self.buffer.selected_range.is_empty() {
      return;
    }
    let slice = self.buffer.content[self.buffer.selected_range.clone()].to_string();
    cx.write_to_clipboard(ClipboardItem::new_string(slice));
    self.buffer.replace_text_in_range(None, "");
    self.emit_change(window, cx);
  }

  fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
    if !self.disabled {
      cx.emit(InputSubmitted);
    }
  }

  fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
    window.focus(&self.focus_handle, cx);
    window.request_virtual_keyboard();
    self.is_selecting = true;
    let idx = self.index_for_mouse_position(event.position);
    if event.modifiers.shift {
      self.buffer.select_to(idx);
    } else {
      self.buffer.move_to(idx);
    }
    self.notify_selection(window, cx);
  }

  fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
    self.is_selecting = false;
  }

  fn on_mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
    if self.is_selecting {
      let idx = self.index_for_mouse_position(event.position);
      self.buffer.select_to(idx);
      self.notify_selection(window, cx);
    }
  }

  fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
    if self.buffer.content.is_empty() {
      return 0;
    }
    let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref()) else {
      return 0;
    };
    let local_x = (position.x - bounds.left() + self.scroll_x).max(px(0.0));
    line.closest_index_for_x(local_x)
  }
}

impl Focusable for TextInput {
  fn focus_handle(&self, _: &App) -> FocusHandle {
    self.focus_handle.clone()
  }
}

impl EntityInputHandler for TextInput {
  fn text_for_range(
    &mut self,
    range_utf16: Range<usize>,
    actual_range: &mut Option<Range<usize>>,
    _window: &mut Window,
    _cx: &mut Context<Self>,
  ) -> Option<String> {
    let range = self.buffer.range_from_utf16(&range_utf16);
    actual_range.replace(self.buffer.range_to_utf16(&range));
    Some(self.buffer.content[range].to_string())
  }

  fn selected_text_range(
    &mut self,
    _ignore_disabled_input: bool,
    _window: &mut Window,
    _cx: &mut Context<Self>,
  ) -> Option<UTF16Selection> {
    Some(UTF16Selection {
      range: self.buffer.range_to_utf16(&self.buffer.selected_range),
      reversed: self.buffer.selection_reversed,
    })
  }

  fn set_selected_text_range(
    &mut self,
    range_utf16: Range<usize>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) {
    self.buffer.selected_range = self.buffer.range_from_utf16(&range_utf16);
    self.buffer.selection_reversed = false;
    self.notify_selection(window, cx);
  }

  fn text_length_utf16(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
    Some(self.buffer.content.encode_utf16().count())
  }

  fn marked_text_range(
    &self,
    _window: &mut Window,
    _cx: &mut Context<Self>,
  ) -> Option<Range<usize>> {
    self
      .buffer
      .marked_range
      .as_ref()
      .map(|r| self.buffer.range_to_utf16(r))
  }

  fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
    self.buffer.marked_range = None;
    window.notify_text_input_changed(&self.focus_handle);
    cx.notify();
  }

  fn replace_text_in_range(
    &mut self,
    range_utf16: Option<Range<usize>>,
    new_text: &str,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) {
    if self.disabled {
      return;
    }
    self.buffer.replace_text_in_range(range_utf16, new_text);
    self.emit_change(window, cx);
  }

  fn replace_and_mark_text_in_range(
    &mut self,
    range_utf16: Option<Range<usize>>,
    new_text: &str,
    new_selected_range_utf16: Option<Range<usize>>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) {
    if self.disabled {
      return;
    }
    self
      .buffer
      .replace_and_mark_text_in_range(range_utf16, new_text, new_selected_range_utf16);
    self.emit_change(window, cx);
  }

  fn bounds_for_range(
    &mut self,
    range_utf16: Range<usize>,
    bounds: Bounds<Pixels>,
    _window: &mut Window,
    _cx: &mut Context<Self>,
  ) -> Option<Bounds<Pixels>> {
    let last_layout = self.last_layout.as_ref()?;
    if last_layout.text.as_ref() != self.buffer.content {
      return None;
    }
    let range = self.buffer.range_from_utf16(&range_utf16);
    Some(Bounds::from_corners(
      point(
        bounds.left() + last_layout.x_for_index(range.start) - self.scroll_x,
        bounds.top(),
      ),
      point(
        bounds.left() + last_layout.x_for_index(range.end) - self.scroll_x,
        bounds.bottom(),
      ),
    ))
  }

  fn selection_bounds_for_range(
    &mut self,
    range_utf16: Range<usize>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut Context<Self>,
  ) -> Vec<Bounds<Pixels>> {
    self
      .bounds_for_range(range_utf16, bounds, window, cx)
      .into_iter()
      .collect()
  }

  fn character_index_for_point(
    &mut self,
    point: Point<Pixels>,
    _window: &mut Window,
    _cx: &mut Context<Self>,
  ) -> Option<usize> {
    let line_point = self.last_bounds?.localize(&point)?;
    let last_layout = self.last_layout.as_ref()?;
    if last_layout.text.as_ref() != self.buffer.content {
      return None;
    }
    let utf8_index = last_layout.closest_index_for_x((line_point.x + self.scroll_x).max(px(0.0)));
    Some(self.buffer.offset_to_utf16(utf8_index))
  }
}

struct TextElement {
  input: Entity<TextInput>,
}

struct PrepaintState {
  line: Option<ShapedLine>,
  cursor: Option<PaintQuad>,
  selection: Option<PaintQuad>,
  scroll_x: Pixels,
}

impl Element for TextElement {
  type RequestLayoutState = ();
  type PrepaintState = PrepaintState;

  fn id(&self) -> Option<ElementId> {
    None
  }

  fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
    None
  }

  fn request_layout(
    &mut self,
    _id: Option<&GlobalElementId>,
    _inspector_id: Option<&gpui::InspectorElementId>,
    window: &mut Window,
    cx: &mut App,
  ) -> (LayoutId, Self::RequestLayoutState) {
    let mut style = Style::default();
    style.size.width = relative(1.0).into();
    style.size.height = window.line_height().into();
    (window.request_layout(style, [], cx), ())
  }

  fn prepaint(
    &mut self,
    _id: Option<&GlobalElementId>,
    _inspector_id: Option<&gpui::InspectorElementId>,
    bounds: Bounds<Pixels>,
    _request_layout: &mut Self::RequestLayoutState,
    window: &mut Window,
    cx: &mut App,
  ) -> Self::PrepaintState {
    let input = self.input.read(cx);
    let palette = Palette::for_mode(input.theme);
    let is_empty = input.buffer.content.is_empty();
    let selected_range = input.buffer.selected_range.clone();
    let cursor = input.buffer.cursor_offset();
    let style = window.text_style();

    let (display_text, text_color): (SharedString, _) = if is_empty {
      (input.placeholder.clone(), palette.text_placeholder)
    } else if input.disabled {
      (input.buffer.content.clone().into(), palette.text_muted)
    } else {
      (input.buffer.content.clone().into(), palette.text)
    };

    let base_run = TextRun {
      len: display_text.len(),
      font: style.font(),
      color: text_color,
      background_color: None,
      underline: None,
      strikethrough: None,
    };

    let runs = if !is_empty && let Some(marked) = input.buffer.marked_range.as_ref() {
      vec![
        TextRun {
          len: marked.start,
          ..base_run.clone()
        },
        TextRun {
          len: marked.end - marked.start,
          underline: Some(UnderlineStyle {
            color: Some(palette.accent),
            thickness: px(1.5),
            wavy: false,
          }),
          ..base_run.clone()
        },
        TextRun {
          len: display_text.len().saturating_sub(marked.end),
          ..base_run
        },
      ]
      .into_iter()
      .filter(|r| r.len > 0)
      .collect()
    } else {
      vec![base_run]
    };

    let font_size = style.font_size.to_pixels(window.rem_size());
    let line = window
      .text_system()
      .shape_line(display_text, font_size, &runs, None);

    // 根据光标水平像素坐标动态调整横向视口偏移，确保超长 Windows 路径输入时光标始终可见
    let cursor_x = if is_empty {
      px(0.0)
    } else {
      line.x_for_index(cursor)
    };
    let visible_w = (bounds.size.width - px(6.0)).max(px(16.0));
    let mut scroll_x = input.scroll_x;
    if cursor_x < scroll_x {
      scroll_x = cursor_x;
    } else if cursor_x > scroll_x + visible_w {
      scroll_x = cursor_x - visible_w;
    }
    let max_scroll = (line.width - visible_w).max(px(0.0));
    scroll_x = scroll_x.min(max_scroll).max(px(0.0));

    let (selection, cursor_quad) = if selected_range.is_empty() || is_empty {
      (
        None,
        Some(fill(
          Bounds::new(
            point(bounds.left() + cursor_x - scroll_x, bounds.top()),
            size(px(2.0), bounds.bottom() - bounds.top()),
          ),
          palette.accent,
        )),
      )
    } else {
      let sel_start = (line.x_for_index(selected_range.start) - scroll_x).max(px(0.0));
      let sel_end = (line.x_for_index(selected_range.end) - scroll_x).min(bounds.size.width);
      (
        Some(fill(
          Bounds::from_corners(
            point(bounds.left() + sel_start, bounds.top()),
            point(bounds.left() + sel_end.max(sel_start), bounds.bottom()),
          ),
          palette.selection,
        )),
        None,
      )
    };

    PrepaintState {
      line: Some(line),
      cursor: cursor_quad,
      selection,
      scroll_x,
    }
  }

  fn paint(
    &mut self,
    _id: Option<&GlobalElementId>,
    _inspector_id: Option<&gpui::InspectorElementId>,
    bounds: Bounds<Pixels>,
    _request_layout: &mut Self::RequestLayoutState,
    prepaint: &mut Self::PrepaintState,
    window: &mut Window,
    cx: &mut App,
  ) {
    let (focus_handle, disabled) = {
      let input = self.input.read(cx);
      (input.focus_handle.clone(), input.disabled)
    };

    if !disabled {
      window.handle_input(
        &focus_handle,
        ElementInputHandler::new(bounds, self.input.clone()),
        cx,
      );
    }

    if let Some(selection) = prepaint.selection.take() {
      window.paint_quad(selection);
    }

    let line = prepaint.line.take().unwrap();
    let paint_origin = point(bounds.origin.x - prepaint.scroll_x, bounds.origin.y);
    let _ = line.paint(
      paint_origin,
      window.line_height(),
      gpui::TextAlign::Left,
      None,
      window,
      cx,
    );

    if !disabled
      && focus_handle.is_focused(window)
      && let Some(cursor) = prepaint.cursor.take()
    {
      window.paint_quad(cursor);
    }

    let next_scroll_x = prepaint.scroll_x;
    self.input.update(cx, |input, _cx| {
      input.last_layout = Some(line);
      input.last_bounds = Some(bounds);
      input.scroll_x = next_scroll_x;
    });
  }
}

impl Render for TextInput {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let palette = Palette::for_mode(self.theme);
    let focused = self.focus_handle.is_focused(window) && !self.disabled;
    let border_color = if focused {
      palette.border_focus
    } else {
      palette.border
    };

    div()
      .w_full()
      .flex()
      .items_center()
      .key_context("WinAppImgInput")
      .track_focus(&self.focus_handle)
      .cursor(if self.disabled {
        CursorStyle::Arrow
      } else {
        CursorStyle::IBeam
      })
      .on_action(cx.listener(Self::backspace))
      .on_action(cx.listener(Self::delete))
      .on_action(cx.listener(Self::left))
      .on_action(cx.listener(Self::right))
      .on_action(cx.listener(Self::select_left))
      .on_action(cx.listener(Self::select_right))
      .on_action(cx.listener(Self::select_all))
      .on_action(cx.listener(Self::home))
      .on_action(cx.listener(Self::end))
      .on_action(cx.listener(Self::paste))
      .on_action(cx.listener(Self::cut))
      .on_action(cx.listener(Self::copy))
      .on_action(cx.listener(Self::submit))
      .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
      .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
      .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
      .on_mouse_move(cx.listener(Self::on_mouse_move))
      .h(px(34.0))
      .px_3()
      .rounded_md()
      .border_1()
      .border_color(border_color)
      .bg(if self.disabled {
        palette.subtle_bg
      } else {
        palette.input_bg
      })
      .text_size(px(13.0))
      .line_height(px(20.0))
      .overflow_hidden()
      .child(TextElement { input: cx.entity() })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn text_buffer_utf16_mapping_handles_cjk_and_surrogate_pairs() {
    let buf = TextBuffer::new("A😀中B");
    // UTF-8 长度：A(1) + 😀(4) + 中(3) + B(1) = 9
    // UTF-16 长度：A(1) + 😀(2) + 中(1) + B(1) = 5
    assert_eq!(buf.content.len(), 9);
    assert_eq!(buf.offset_to_utf16(0), 0);
    assert_eq!(buf.offset_to_utf16(1), 1);
    assert_eq!(buf.offset_to_utf16(5), 3);
    assert_eq!(buf.offset_to_utf16(8), 4);
    assert_eq!(buf.offset_to_utf16(9), 5);

    assert_eq!(buf.offset_from_utf16(3), 5);
    assert_eq!(buf.offset_from_utf16(4), 8);
  }

  #[test]
  fn text_buffer_ime_marked_replacement_and_commit() {
    let mut buf = TextBuffer::new("C:\\");
    // 模拟中文输入法正在预编辑拼音 "ying yong"
    buf.replace_and_mark_text_in_range(None, "ying yong", Some(4..9));
    assert_eq!(buf.content, "C:\\ying yong");
    assert_eq!(buf.marked_range, Some(3..12));

    // 输入法上屏确认汉字“应用”时应自动替换预编辑区间并清空 marked_range
    buf.replace_text_in_range(None, "应用");
    assert_eq!(buf.content, "C:\\应用");
    assert_eq!(buf.marked_range, None);
    assert_eq!(buf.cursor_offset(), "C:\\应用".len());
  }

  #[test]
  fn text_buffer_sanitizes_multiline_paste_into_single_line() {
    let mut buf = TextBuffer::new("");
    buf.replace_text_in_range(None, "app.exe\r\n--config\nconf.ini");
    // 单行输入控件不应保留换行符，避免破坏渲染高度
    assert_eq!(buf.content, "app.exe --config conf.ini");
  }
}
