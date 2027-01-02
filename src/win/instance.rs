use std::{
  fs::File,
  io::{Error, Result},
  os::windows::io::AsRawHandle,
  path::Path,
  ptr::null,
};

use crate::{PathConvert, payload::LauncherPayload, win::StringConvert};
use windows_sys::Win32::{
  Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, FALSE, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
  },
  Storage::FileSystem::GetFinalPathNameByHandleW,
  System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};

/// 已取得所有权的命名互斥体句柄，销毁时自动释放所有权并关闭内核句柄
struct OwnedMutex(HANDLE);

// SAFETY: 内核互斥体句柄跨线程移动安全；释放操作仅在独占拥有的 `Drop` 中执行一次。
unsafe impl Send for OwnedMutex {}

impl Drop for OwnedMutex {
  fn drop(&mut self) {
    if !self.0.is_null() {
      unsafe {
        let _ = ReleaseMutex(self.0);
        CloseHandle(self.0);
      }
    }
  }
}

/// 单实例运行期守卫：在启动器整个生命周期内持有当前会话命名互斥体
pub struct SingleInstanceGuard {
  _handles: Vec<OwnedMutex>,
}

/// 通过已打开的文件句柄解析最终规范化路径（消除软硬链接、8.3 短文件名与相对路径差异）
fn resolve_final_exe_path(path: &Path, file: &File) -> String {
  let mut buf = vec![0u16; 260];
  let len = unsafe {
    GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
  } as usize;

  if len > 0 {
    if len < buf.len() {
      return String::from_utf16_lossy(&buf[..len]);
    }
    buf.resize(len + 1, 0);
    let retry_len = unsafe {
      GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if retry_len > 0 && retry_len < buf.len() {
      return String::from_utf16_lossy(&buf[..retry_len]);
    }
  }

  path
    .to_absolute()
    .unwrap_or_else(|_| path.to_path_buf())
    .to_string_lossy()
    .into_owned()
}

/// 非阻塞尝试获取单个命名互斥体的独占所有权
///
/// - `Ok(Some(handle))`：成功获取所有权（包括接管异常终止进程遗留的 `WAIT_ABANDONED` 互斥体）
/// - `Ok(None)`：已有另一个存活实例持有该互斥体（含高完整性管理员实例导致的 `ERROR_ACCESS_DENIED`）
/// - `Err(err)`：其他系统调用失败
fn try_acquire_named_mutex(name: &str) -> Result<Option<OwnedMutex>> {
  let wide = name.to_wide();
  // SAFETY: `wide` 以 NUL 结尾且在调用期间有效；`bInitialOwner` 传 `FALSE`，由 `WaitForSingleObject(..., 0)` 原子获取所有权。
  let handle = unsafe { CreateMutexW(null(), FALSE, wide.as_ptr()) };
  if handle.is_null() {
    let err = unsafe { GetLastError() };
    if err == ERROR_ACCESS_DENIED {
      return Ok(None);
    }
    return Err(Error::from_raw_os_error(err as i32));
  }

  let rc = unsafe { WaitForSingleObject(handle, 0) };
  match rc {
    WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(OwnedMutex(handle))),
    WAIT_TIMEOUT => {
      unsafe {
        CloseHandle(handle);
      }
      Ok(None)
    }
    _ => {
      let err = unsafe { GetLastError() };
      unsafe {
        CloseHandle(handle);
      }
      Err(Error::from_raw_os_error(err as i32))
    }
  }
}

impl SingleInstanceGuard {
  /// 尝试为当前启动器进程获取单实例锁
  ///
  /// 返回 `Ok(Some(guard))` 表示当前是唯一实例；返回 `Ok(None)` 表示检测到已有实例在运行。
  pub fn try_acquire(path: &Path, file: &File, payload: &LauncherPayload) -> Result<Option<Self>> {
    let resolved_path = resolve_final_exe_path(path, file);
    Self::try_acquire_for_names(&payload.single_instance_mutex_names(&resolved_path))
  }

  /// 按给定的命名互斥体集合依次非阻塞加锁；任一互斥体已被占用时立即回滚释放已持有的锁并返回 `Ok(None)`
  fn try_acquire_for_names(names: &[String]) -> Result<Option<Self>> {
    let mut handles = Vec::with_capacity(names.len());
    for name in names {
      match try_acquire_named_mutex(name)? {
        Some(h) => handles.push(h),
        None => return Ok(None),
      }
    }
    Ok(Some(Self { _handles: handles }))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::payload::{PayloadData, WritableType};
  use std::thread;

  fn sample_payload(seed: u64, exe: &str) -> LauncherPayload {
    LauncherPayload {
      depend: PayloadData {
        offset: 0,
        length: 0,
        hash: 0,
      },
      image: PayloadData {
        offset: 512,
        length: 8192,
        hash: seed,
      },
      exe_path: exe.to_string(),
      exe_args: Vec::new(),
      exe_workdir: None,
      exe_external: false,
      exe_started_time: 0,
      exe_console: false,
      exe_writable: WritableType::None,
      exe_single_instance: true,
    }
  }

  #[test]
  fn single_instance_guard_blocks_contending_owner_and_releases_on_drop() {
    // 使用随机种子隔离测试命名空间，避免与其他并发测试冲突
    let seed = fastrand::u64(..);
    let path_a = format!(r"C:\WinAppImgTest\{seed}\AppA.exe");
    let path_a_copy = format!(r"D:\WinAppImgTestCopy\{seed}\AppA.exe");
    let path_b = format!(r"C:\WinAppImgTest\{seed}\AppB.exe");

    let payload_a = sample_payload(seed ^ 0xA5A5_5A5A, "app_a.exe");
    let payload_a_v2 = sample_payload(seed ^ 0xFFFF_0000, "app_a.exe");
    let payload_b = sample_payload(seed ^ 0x1111_2222, "app_b.exe");

    let names_a = payload_a.single_instance_mutex_names(&path_a);
    let guard = SingleInstanceGuard::try_acquire_for_names(&names_a)
      .unwrap()
      .expect("首个实例应成功获取单实例锁");

    // 另一线程（模拟第二个进程）以相同路径或副本路径启动同一镜像时均必须被阻止
    let names_same = names_a.clone();
    let blocked_same = thread::spawn(move || {
      SingleInstanceGuard::try_acquire_for_names(&names_same)
        .unwrap()
        .is_none()
    })
    .join()
    .unwrap();
    assert!(blocked_same, "同路径重复启动必须被阻止");

    let names_copy = payload_a.single_instance_mutex_names(&path_a_copy);
    let blocked_copy = thread::spawn(move || {
      SingleInstanceGuard::try_acquire_for_names(&names_copy)
        .unwrap()
        .is_none()
    })
    .join()
    .unwrap();
    assert!(
      blocked_copy,
      "不同目录下的同一镜像副本也必须被 Image 互斥体阻止"
    );

    let names_same_path_new_ver = payload_a_v2.single_instance_mutex_names(&path_a);
    let blocked_path = thread::spawn(move || {
      SingleInstanceGuard::try_acquire_for_names(&names_same_path_new_ver)
        .unwrap()
        .is_none()
    })
    .join()
    .unwrap();
    assert!(
      blocked_path,
      "同路径下的新版本在旧实例退出前必须被 Path 互斥体阻止"
    );

    // 不同应用互不干扰
    let names_b = payload_b.single_instance_mutex_names(&path_b);
    let allowed_other = thread::spawn(move || {
      SingleInstanceGuard::try_acquire_for_names(&names_b)
        .unwrap()
        .is_some()
    })
    .join()
    .unwrap();
    assert!(allowed_other, "不同应用应当允许同时运行");

    // 首个实例退出释放后，后续启动应立即恢复可用
    drop(guard);
    let reacquired = thread::spawn(move || {
      SingleInstanceGuard::try_acquire_for_names(&names_a)
        .unwrap()
        .is_some()
    })
    .join()
    .unwrap();
    assert!(reacquired, "原实例释放后应允许重新启动");
  }
}
