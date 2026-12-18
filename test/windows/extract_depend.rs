#![cfg(windows)]

use std::{env, fs, io, path::PathBuf};
use win_appimg::dwarfs;

#[test]
#[ignore = "requires the dependency image produced by post_build"]
fn extract_dependency_bundle() -> io::Result<()> {
  let image = PathBuf::from(env::var_os("WIN_APPIMG_TEST_DEPEND_IMAGE").expect("dependency image"));
  let dest = PathBuf::from(env::var_os("WIN_APPIMG_TEST_DEPEND_DEST").expect("extraction path"));
  // Same DwarFS reader as PayloadData::extract; this is a standalone image at offset zero.
  dwarfs::extract(&image, 0, fs::metadata(&image)?.len(), &dest)?;
  assert!(dest.join("install.cmd").is_file());
  Ok(())
}
