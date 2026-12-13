//! 智能免二次压缩（Smart Store Bypass）。
//!
//! 打包 ZIP 时，对高熵/已压缩扩展名及极小文件（< 64 B）按条目自动切换为 `Store`
//! 直通写入，节省 CPU 且保持 ZIP 中央目录完整，Bandizip 依然可直接浏览和单文件提取。
//! 注：按 Stage 1 复核结论，明确排除 `.ts` 以防误跳 TypeScript 源码文件。

use std::path::Path;

use crate::filter::final_extension_lower;

pub const SMART_STORE_MIN_COMPRESS_BYTES: u64 = 64;

pub const PRECOMPRESSED_EXTENSIONS: &[&str] = &[
    // Archives & compressed packages
    "zip", "7z", "rar", "zst", "zstd", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "lz4", "br", "cab",
    "iso", "dmg", "apk", "ipa", "jar", "whl", "nupkg", "deb", "rpm",
    // Video & audio (intentionally excluding `.ts` to avoid skipping TypeScript sources)
    "mp4", "m4v", "mkv", "avi", "mov", "wmv", "flv", "webm", "m2ts", "mp3", "aac", "m4a", "ogg",
    "opus", "flac", // Compressed images & modern container docs
    "jpg", "jpeg", "png", "webp", "avif", "heic", "heif", "gif", "pdf", "docx", "xlsx", "pptx",
    "epub",
];

/// 判断该文件在启用 Smart Store Bypass 时是否应直通 `Store`。
pub fn should_store_bypass(path: &Path, file_size: u64, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    if file_size < SMART_STORE_MIN_COMPRESS_BYTES {
        return true;
    }
    let Some(ext) = final_extension_lower(path) else {
        return false;
    };
    PRECOMPRESSED_EXTENSIONS.contains(&ext.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypasses_precompressed_and_tiny_files_but_compresses_text_and_ts() {
        assert!(should_store_bypass(Path::new("photo.JPG"), 1024, true));
        assert!(should_store_bypass(Path::new("movie.mp4"), 1024, true));
        assert!(should_store_bypass(Path::new("archive.zip"), 1024, true));
        assert!(should_store_bypass(Path::new("doc.pdf"), 1024, true));
        assert!(should_store_bypass(Path::new("tiny.txt"), 32, true));

        assert!(!should_store_bypass(Path::new("notes.txt"), 1024, true));
        assert!(!should_store_bypass(Path::new("app.ts"), 1024, true));
        assert!(!should_store_bypass(Path::new("data.json"), 1024, true));
        assert!(!should_store_bypass(Path::new("photo.jpg"), 1024, false));
    }
}
