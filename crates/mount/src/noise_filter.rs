/// 判断文件名是否属于 macOS 访达 / Spotlight / QuickLook 隐式探测噪声文件
///
/// 拦截这些文件可显著减少对夸克网盘 API 的无效 lookup 请求并避免污染云端目录。
pub fn is_macos_junk_name(name: &str) -> bool {
    if name.starts_with("._") {
        return true;
    }
    matches!(
        name,
        ".DS_Store"
            | ".Spotlight-V100"
            | ".Trashes"
            | ".fseventsd"
            | ".TemporaryItems"
            | ".ql_disablethumbnails"
            | ".ql_disablecache"
            | ".metadata_never_index"
            | ".metadata_never_index_unless_rootfs"
            | ".VolumeIcon.icns"
            | "Icon\r"
            | "mach_kernel"
            | ".hidden"
    )
}

#[cfg(test)]
mod tests {
    use super::is_macos_junk_name;

    #[test]
    fn filters_macos_hidden_junk_but_allows_normal_files() {
        assert!(is_macos_junk_name(".DS_Store"));
        assert!(is_macos_junk_name("._movie.mkv"));
        assert!(is_macos_junk_name(".Spotlight-V100"));
        assert!(!is_macos_junk_name("movie.mkv"));
        assert!(!is_macos_junk_name(".gitignore"));
    }
}
