use std::{env, fs, io, path::PathBuf};

extern crate win_appimg;

use win_appimg::dwarfs;

fn main() -> io::Result<()> {
  let mut args = env::args_os().skip(1);
  let (Some(image), Some(dest), None) = (args.next(), args.next(), args.next()) else {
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
