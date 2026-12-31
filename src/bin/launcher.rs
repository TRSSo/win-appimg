#![windows_subsystem = "windows"]
use std::{env, fs::File, io::Result};

use tempfile::tempdir;
use win_appimg::{
  include_lang, ok,
  payload::{LauncherPayload, get_payload},
  win::{dialog, instance::SingleInstanceGuard, launcher::Launcher},
};
use windows_sys::Win32::{Foundation::ERROR_ALREADY_EXISTS, System::Threading::ExitProcess};

include_lang!();

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// 读取内嵌启动信息并启动应用，返回应用的退出码
fn launch() -> Result<u32> {
  let path = env::current_exe()?;
  let mut file = File::open(&path)?;
  let payload = get_payload::<LauncherPayload>(&mut file)?;
  // 单实例锁必须在 tempdir 之前声明，确保在应用退出且临时挂载目录彻底清理完毕后才释放互斥体
  let _instance_guard = if payload.exe_single_instance {
    match SingleInstanceGuard::try_acquire(&path, &file, &payload)? {
      Some(guard) => Some(guard),
      None => {
        let app_name = path
          .file_name()
          .and_then(|s| s.to_str())
          .filter(|s| !s.is_empty())
          .unwrap_or(&payload.exe_path);
        let detail = m!(AlreadyRunningDetail, app_name);
        if payload.exe_console {
          eprintln!("{detail}");
        }
        ok!(
          dialog::Icon::Warning,
          m!(AlreadyRunningTitle),
          m!(AlreadyRunningPrompt),
          &detail
        );
        return Ok(ERROR_ALREADY_EXISTS);
      }
    }
  } else {
    None
  };
  let tempdir = tempdir()?;
  let mut launcher = Launcher::from(&path, &mut file, &payload, &tempdir);
  Ok(launcher.start())
}

/// 读取内嵌启动信息启动应用，失败时弹窗显示错误，并以退出码结束进程
fn main() {
  init_lang();
  match launch() {
    Ok(code) => unsafe { ExitProcess(code) },
    Err(err) => {
      ok!(
        dialog::Icon::Error,
        m!(Error),
        &err.to_string(),
        &format!("{err:?}")
      );
      unsafe { ExitProcess(u32::MAX) };
    }
  }
}
