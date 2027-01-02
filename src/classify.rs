//! File type detection (magic bytes + extension), automatic organization categories,
//! incompressibility detection, and non-destructive filename conflict resolution.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    path::Path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Photographs,
    Documents,
    Software,
    Music,
    Videos,
    Other,
}

impl Category {
    pub fn folder_name(self) -> &'static str {
        match self {
            Category::Photographs => "Photographs",
            Category::Documents => "Documents",
            Category::Software => "Software",
            Category::Music => "Music",
            Category::Videos => "Videos",
            Category::Other => "Other",
        }
    }

    pub fn all() -> [Category; 6] {
        [
            Category::Photographs,
            Category::Documents,
            Category::Software,
            Category::Music,
            Category::Videos,
            Category::Other,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    Auto,
    Preserve,
    Manual,
}

impl ImportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ImportMode::Auto => "auto",
            ImportMode::Preserve => "preserve",
            ImportMode::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedKind {
    Jpeg,
    Image,
    Document,
    Software,
    Audio,
    Video,
    Other,
}

/// Read up to 64 KiB header/sample for signature and entropy inspection.
pub fn read_sample(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 65536];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// True if header matches JPEG SOI + marker (FF D8 FF).
pub fn is_jpeg_signature(sample: &[u8]) -> bool {
    sample.len() >= 3 && sample[0] == 0xFF && sample[1] == 0xD8 && sample[2] == 0xFF
}

/// Detect file kind using magic byte signatures first, then extension fallback.
pub fn detect_kind(path: &Path, sample: &[u8]) -> DetectedKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // 1. Magic byte signatures
    if is_jpeg_signature(sample) {
        return DetectedKind::Jpeg;
    }
    // PNG
    if sample.starts_with(b"\x89PNG\r\n\x1a\n") {
        return DetectedKind::Image;
    }
    // GIF
    if sample.starts_with(b"GIF87a") || sample.starts_with(b"GIF89a") {
        return DetectedKind::Image;
    }
    // JPEG XL codestream or container
    if sample.starts_with(&[0xFF, 0x0A])
        || sample.starts_with(&[0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A])
    {
        return DetectedKind::Image;
    }
    // TIFF (LE / BE)
    if sample.starts_with(b"II*\x00") || sample.starts_with(b"MM\x00*") {
        return DetectedKind::Image;
    }
    // BMP
    if sample.starts_with(b"BM") && sample.len() >= 14 && (ext == "bmp" || ext.is_empty()) {
        return DetectedKind::Image;
    }
    // RIFF container: WebP, WAV, AVI
    if sample.len() >= 12 && &sample[0..4] == b"RIFF" {
        match &sample[8..12] {
            b"WEBP" => return DetectedKind::Image,
            b"WAVE" => return DetectedKind::Audio,
            b"AVI " => return DetectedKind::Video,
            _ => {}
        }
    }
    // PDF
    if sample.starts_with(b"%PDF-") {
        return DetectedKind::Document;
    }
    // ISO BMFF (ftyp box): HEIC/AVIF/MP4/MOV/M4A
    if sample.len() >= 12 && &sample[4..8] == b"ftyp" {
        let brand = &sample[8..12];
        if matches!(brand, b"heic" | b"heix" | b"hevc" | b"mif1" | b"avif") {
            return DetectedKind::Image;
        }
        if matches!(brand, b"M4A " | b"M4B ") {
            return DetectedKind::Audio;
        }
        return DetectedKind::Video;
    }
    // Matroska / WebM (EBML)
    if sample.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return DetectedKind::Video;
    }
    // Audio signatures: FLAC, Ogg, ID3/MP3, AIFF, MIDI
    if sample.starts_with(b"fLaC")
        || sample.starts_with(b"OggS")
        || sample.starts_with(b"ID3")
        || sample.starts_with(b"MThd")
        || (sample.len() >= 12 && &sample[0..4] == b"FORM" && &sample[8..12] == b"AIFF")
        || (sample.len() >= 2 && sample[0] == 0xFF && (sample[1] & 0xE0) == 0xE0 && ext == "mp3")
    {
        return DetectedKind::Audio;
    }
    // Executables & disk images: ELF, Mach-O (32/64/universal), PE/MZ, xar/pkg, DMG/zlib/xz/zstd/7z/gzip/bzip2
    if sample.starts_with(b"\x7FELF")
        || sample.starts_with(&[0xCF, 0xFA, 0xED, 0xFE]) // Mach-O 64-bit LE (ARM64/x86_64)
        || sample.starts_with(&[0xCE, 0xFA, 0xED, 0xFE]) // Mach-O 32-bit LE
        || sample.starts_with(&[0xFE, 0xED, 0xFA, 0xCF]) // Mach-O 64-bit BE
        || sample.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]) // Mach-O fat / Java class
        || sample.starts_with(b"xar!") // macOS .pkg
        || sample.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) // xz
        || sample.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) // zstd
        || sample.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) // 7z
        || sample.starts_with(&[0x1F, 0x8B]) // gzip
        || sample.starts_with(b"BZh") // bzip2
        || sample.starts_with(b"Rar!") // rar
        || sample.starts_with(b"!<arch>\n") // deb / ar
        || sample.starts_with(&[0xED, 0xAB, 0xEE, 0xDB]) // rpm
    {
        return DetectedKind::Software;
    }
    // ZIP container: disambiguate Office/EPUB documents vs Software archives
    if sample.starts_with(b"PK\x03\x04") || sample.starts_with(b"PK\x05\x06") {
        if matches!(
            ext.as_str(),
            "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "epub" | "pages" | "numbers" | "key"
        ) {
            return DetectedKind::Document;
        }
        return DetectedKind::Software;
    }
    // Shebang scripts
    if sample.starts_with(b"#!") {
        return DetectedKind::Software;
    }

    // 2. Extension fallback
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" => DetectedKind::Jpeg,
        "png" | "gif" | "webp" | "heic" | "heif" | "avif" | "tif" | "tiff" | "bmp" | "jxl"
        | "dng" | "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2" | "svg" | "ico" | "psd" => {
            DetectedKind::Image
        }
        "pdf" | "txt" | "md" | "markdown" | "rst" | "rtf" | "doc" | "docx" | "odt" | "xls"
        | "xlsx" | "ods" | "csv" | "tsv" | "ppt" | "pptx" | "odp" | "epub" | "pages"
        | "numbers" | "key" | "tex" | "log" | "json" | "yaml" | "yml" | "toml" | "xml"
        | "html" | "htm" => DetectedKind::Document,
        "dmg" | "pkg" | "app" | "iso" | "img" | "deb" | "rpm" | "msi" | "exe" | "dll" | "dylib"
        | "so" | "a" | "tar" | "tgz" | "gz" | "bz2" | "xz" | "zst" | "zip" | "7z" | "rar"
        | "jar" | "whl" | "wasm" | "rs" | "c" | "cc" | "cpp" | "h" | "hpp" | "py" | "js"
        | "mjs" | "ts" | "tsx" | "go" | "java" | "swift" | "sh" | "zsh" | "bash" | "Makefile" => {
            DetectedKind::Software
        }
        "mp3" | "flac" | "wav" | "aiff" | "aif" | "ogg" | "opus" | "m4a" | "aac" | "wma"
        | "alac" | "mid" | "midi" => DetectedKind::Audio,
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" | "mpg" | "mpeg" | "wmv" | "flv"
        | "mts" | "m2ts" | "ts_vid" | "3gp" => DetectedKind::Video,
        _ => DetectedKind::Other,
    }
}

pub fn categorize(path: &Path, sample: &[u8]) -> Category {
    match detect_kind(path, sample) {
        DetectedKind::Jpeg | DetectedKind::Image => Category::Photographs,
        DetectedKind::Document => Category::Documents,
        DetectedKind::Software => Category::Software,
        DetectedKind::Audio => Category::Music,
        DetectedKind::Video => Category::Videos,
        DetectedKind::Other => Category::Other,
    }
}

/// Returns true when a file is already strongly compressed or high-entropy random data
/// and should be stored directly rather than spending CPU on general-purpose compression.
/// Note: JPEGs are handled separately by reversible JPEG XL transcoding first; if JXL
/// is skipped or unavailable, JPEG falls back to direct storage.
pub fn is_incompressible(path: &Path, sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // Known pre-compressed container signatures
    if sample.starts_with(b"\x89PNG\r\n\x1a\n")
        || sample.starts_with(b"GIF87a")
        || sample.starts_with(b"GIF89a")
        || sample.starts_with(&[0xFF, 0x0A])
        || sample.starts_with(&[0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' '])
        || sample.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00])
        || sample.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
        || sample.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C])
        || sample.starts_with(&[0x1F, 0x8B])
        || sample.starts_with(b"BZh")
        || sample.starts_with(b"Rar!")
        || sample.starts_with(b"PK\x03\x04")
        || sample.starts_with(b"fLaC")
        || sample.starts_with(b"OggS")
        || sample.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        || (sample.len() >= 12 && &sample[4..8] == b"ftyp")
        || (sample.len() >= 12 && &sample[0..4] == b"RIFF" && &sample[8..12] == b"WEBP")
    {
        return true;
    }

    if matches!(
        ext.as_str(),
        "zip" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" | "mp4" | "mov" | "mkv"
            | "webm" | "m4v" | "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "png" | "webp"
            | "heic" | "avif" | "jxl" | "dmg" | "pkg" | "z"
    ) {
        return true;
    }

    // Shannon entropy heuristic for large enough samples (>= 4 KiB)
    if sample.len() >= 4096 {
        let entropy = shannon_entropy(sample);
        if entropy >= 7.85 {
            return true;
        }
    }

    false
}

pub fn shannon_entropy(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let len = data.len() as f64;
    let mut h = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / len;
            h -= p * p.log2();
        }
    }
    h
}

/// Normalize a virtual path inside an archive (no leading '/', no '..' or '.').
pub fn normalize_virtual_path(raw: &str) -> Result<String, String> {
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Path traversal '..' is not allowed: {raw}"));
        }
        if seg.contains('\0') {
            return Err("NUL byte in path is not allowed".into());
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Non-destructively resolve filename conflicts while preserving the original
/// stem and extension: `Photographs/photo.jpg` -> `Photographs/photo (2).jpg`.
pub fn resolve_conflict(desired_path: &str, existing: &BTreeSet<String>) -> String {
    if !existing.contains(desired_path) {
        return desired_path.to_string();
    }
    let (dir, filename) = match desired_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, desired_path),
    };
    let (stem, ext) = split_stem_ext(filename);
    let mut n = 2u64;
    loop {
        let candidate_name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = match dir {
            Some(d) => format!("{d}/{candidate_name}"),
            None => candidate_name,
        };
        if !existing.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn split_stem_ext(filename: &str) -> (&str, Option<&str>) {
    // Keep leading dot dotfiles intact (e.g. ".gitignore")
    if let Some(dot) = filename.rfind('.') {
        if dot > 0 && dot + 1 < filename.len() {
            return (&filename[..dot], Some(&filename[dot + 1..]));
        }
    }
    (filename, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_overrides_missing_extension() {
        assert_eq!(
            categorize(Path::new("mystery"), b"\xFF\xD8\xFF\xE0\x00\x10JFIF"),
            Category::Photographs
        );
        assert_eq!(
            categorize(Path::new("mystery"), b"%PDF-1.7\n"),
            Category::Documents
        );
        assert_eq!(
            categorize(Path::new("mystery"), b"fLaC\x00\x00\x00\x22"),
            Category::Music
        );
        assert_eq!(
            categorize(Path::new("mystery"), b"\xCF\xFA\xED\xFE\x0C\x00\x00\x01"),
            Category::Software
        );
    }

    #[test]
    fn conflict_resolution_preserves_name_and_extension() {
        let mut set = BTreeSet::new();
        set.insert("Photographs/sunset.jpg".to_string());
        assert_eq!(
            resolve_conflict("Photographs/sunset.jpg", &set),
            "Photographs/sunset (2).jpg"
        );
        set.insert("Photographs/sunset (2).jpg".to_string());
        assert_eq!(
            resolve_conflict("Photographs/sunset.jpg", &set),
            "Photographs/sunset (3).jpg"
        );
    }
}
