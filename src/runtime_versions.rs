//! Bundled Windows runtime releases and their minimum installed versions.

pub const WINFSP_VERSION: (u32, u32, u32) = (2, 2, 26323);
/// WinFsp 安装包下载地址
pub const WINFSP_URL: &str =
  "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi";
/// WinFsp 安装包 SHA256
pub const WINFSP_HASH: &str = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19";

pub const DWARFS_VERSION: (u32, u32, u32) = (0, 15, 10);
/// DwarFS 发布包下载地址
pub const DWARFS_URL: &str =
  "https://github.com/mhx/dwarfs/releases/download/v0.15.10/dwarfs-0.15.10-Windows-AMD64.7z";
/// DwarFS 发布包 SHA256
pub const DWARFS_HASH: &str = "4e6ce735114009a09e759ff440ea615a14f714e4cad02de49862fd01e7d478e5";

pub const OVLFS_VERSION: (u32, u32, u32) = (0, 0, 2);
/// OverlayFS 程序下载地址
pub const OVLFS_URL: &str =
  "https://github.com/TRSSo/WinFsp-OverlayFS/releases/download/v0.0.2/ovlfs-v0.0.2.exe";
/// OverlayFS 程序 SHA256
pub const OVLFS_HASH: &str = "0f0e71c60625da04cc40e1ee6e497e478f69d094df9afa5ee16677874d3c9e75";

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bundle_matches_minimum_runtime_versions() {
    let (a, b, c) = WINFSP_VERSION;
    assert!(WINFSP_URL.ends_with(&format!("/v{a}.{b}/winfsp-{a}.{b}.{c}.msi")));
    let (a, b, c) = DWARFS_VERSION;
    assert!(DWARFS_URL.ends_with(&format!(
      "/v{a}.{b}.{c}/dwarfs-{a}.{b}.{c}-Windows-AMD64.7z"
    )));
    let (a, b, c) = OVLFS_VERSION;
    assert!(OVLFS_URL.ends_with(&format!("/v{a}.{b}.{c}/ovlfs-v{a}.{b}.{c}.exe")));
  }

  #[test]
  fn hash_constants_are_64_hex_chars() {
    for (url, hash) in [
      (WINFSP_URL, WINFSP_HASH),
      (DWARFS_URL, DWARFS_HASH),
      (OVLFS_URL, OVLFS_HASH),
    ] {
      assert!(!url.is_empty(), "下载地址不能为空");
      assert_eq!(hash.len(), 64, "SHA256 应为 64 个十六进制字符: {url}");
      assert!(
        hash.chars().all(|c| c.is_ascii_hexdigit()),
        "SHA256 含非法字符: {hash}"
      );
    }
  }
}
