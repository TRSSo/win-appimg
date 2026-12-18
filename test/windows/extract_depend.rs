use std::{env, fs, io, path::PathBuf};

extern crate win_appimg;

use win_appimg::{dwarfs, win::depend::check_depend};

fn main() -> io::Result<()> {
  let mut args = env::args_os().skip(1);
  let (first, second, extra) = (args.next(), args.next(), args.next());
  if first.as_deref() == Some(std::ffi::OsStr::new("--pack-fixture"))
    && let (Some(source), Some(output), None) = (&second, &extra, args.next())
  {
    win_appimg::dwarfs_enc::Packer::from(
      PathBuf::from(source).as_path(),
      &fs::File::create(output)?,
      win_appimg::dwarfs_enc::CompressParam::Zstd(22),
    )?
    .finish()?;
    return Ok(());
  }
  if first.as_deref() == Some(std::ffi::OsStr::new("--runtime-path"))
    && second.is_none()
  {
    println!("{}", check_depend(true)?.dwarfs_path.display());
    return Ok(());
  }
  if first.as_deref() == Some(std::ffi::OsStr::new("--check-outdated"))
    && let (Some(version), None) = (&second, &extra)
  {
    match check_depend(true) {
      Err(err)
        if err.kind() == io::ErrorKind::Unsupported
          && err.to_string().starts_with("dwarfs ")
          && err.to_string().ends_with(&format!("v{}", version.to_string_lossy())) =>
      {
        println!("{err}");
        return Ok(());
      }
      Err(err) => return Err(err),
      Ok(_) => return Err(io::Error::other("The old runtime was unexpectedly accepted")),
    }
  }
  let (Some(image), Some(dest), None) = (first, second, extra) else {
    return Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      "usage: extract_depend <depend.dwarfs> <destination>",
    ));
  };
  let image = PathBuf::from(image);
  let dest = PathBuf::from(dest);
  // Same reader as PayloadData::extract, but this is a standalone image.
  dwarfs::extract(&image, 0, fs::metadata(&image)?.len(), &dest)?;
  if !dest.join("install.cmd").is_file() {
    return Err(io::Error::new(
      io::ErrorKind::NotFound,
      "the dependency bundle does not contain install.cmd",
    ));
  }
  Ok(())
}
