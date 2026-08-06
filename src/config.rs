//! Persisted settings, and turning a filename template into a safe output path.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use windows::Win32::System::SystemInformation::GetLocalTime;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SourceKind {
    #[default]
    Screen,
    Window,
    Region,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Codec {
    #[default]
    H264,
    Hevc,
}

impl Codec {
    pub const ALL: [Self; 2] = [Self::H264, Self::Hevc];

    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}

/// Capture rectangle in pixels, relative to the top-left of the primary
/// display. Unsigned because region selection is confined to that one display,
/// which by definition starts at the virtual desktop origin.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Region {
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Pull the rectangle inside a frame of the given size, keeping the sides
    /// even. A display can change resolution between choosing a region and
    /// recording it, and the config file can be hand-edited to anything, so
    /// every value here is treated as hostile. Saturating: `x + w` on raw
    /// config values must not be allowed to overflow.
    pub const fn clamped_to(self, width: u32, height: u32) -> Option<Self> {
        let x = if self.x < width { self.x } else { return None };
        let y = if self.y < height { self.y } else { return None };
        let w = if self.x.saturating_add(self.w) > width {
            width - x
        } else {
            self.w
        } & !1;
        let h = if self.y.saturating_add(self.h) > height {
            height - y
        } else {
            self.h
        } & !1;
        if w < 2 || h < 2 {
            return None;
        }
        Some(Self { x, y, w, h })
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the four flags are independent user-facing checkboxes; an enum would obscure that"
)]
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Config {
    pub source: SourceKind,
    pub monitor: usize,
    pub region: Region,
    pub fps: u32,
    pub codec: Codec,
    pub bitrate_mbps: f32,
    pub cursor: bool,
    pub border: bool,
    pub system_audio: bool,
    pub microphone: bool,
    pub hotkey: String,
    pub output_dir: PathBuf,
    pub filename: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source: SourceKind::Screen,
            monitor: 0,
            region: Region::default(),
            fps: 60,
            codec: Codec::H264,
            bitrate_mbps: 12.0,
            cursor: true,
            border: false,
            system_audio: true,
            microphone: false,
            hotkey: "F9".to_owned(),
            output_dir: default_output_dir(),
            filename: "NNSR_{date}_{time}".to_owned(),
        }
    }
}

pub const FPS_CHOICES: [u32; 4] = [24, 30, 60, 120];

impl Config {
    /// Never fails: a missing, unreadable, or malformed config falls back to
    /// defaults rather than blocking startup. `#[serde(default)]` on the struct
    /// means a config written by an older build still loads field-by-field.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)
    }

    fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
        base.join("NNSR").join("config.json")
    }

    /// Resolve the template against the current local time and pick a name that
    /// does not already exist. Always lands inside `output_dir`.
    pub fn output_path(&self) -> PathBuf {
        let (date, time) = local_stamp();
        let stem = render_name(&self.filename, &date, &time);
        unique_path(&self.output_dir, &stem, "mp4")
    }

    /// What `output_path` would produce right now, without touching the disk.
    /// Shown live next to the template box so a bad template is visible before
    /// the user hits record.
    pub fn preview_name(&self) -> String {
        let (date, time) = local_stamp();
        format!("{}.mp4", render_name(&self.filename, &date, &time))
    }

    pub fn bitrate_bps(&self) -> u32 {
        (self.bitrate_mbps * 1_000_000.0) as u32
    }
}

fn default_output_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").map_or_else(
        || PathBuf::from("."),
        |home| PathBuf::from(home).join("Videos").join("NNSR"),
    )
}

/// Local wall-clock date and time as `YYYY-MM-DD` and `HH-MM-SS`.
///
/// Uses `GetLocalTime` so DST and the user's timezone are the OS's problem, not
/// ours. Colons are illegal in Windows filenames, hence dashes in the time.
fn local_stamp() -> (String, String) {
    // SAFETY: GetLocalTime only writes into the SYSTEMTIME it returns.
    let t = unsafe { GetLocalTime() };
    (
        format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay),
        format!("{:02}-{:02}-{:02}", t.wHour, t.wMinute, t.wSecond),
    )
}

/// Windows device names, which are unusable as filenames even with an extension.
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Substitute the template placeholders, then force the result into a single
/// safe filename component.
///
/// This is a trust boundary: `template` is free text the user typed into a box,
/// and the result gets joined onto the output directory. Separators and `..`
/// must not survive, or the file lands somewhere the user did not choose.
pub fn render_name(template: &str, date: &str, time: &str) -> String {
    let rendered = template.replace("{date}", date).replace("{time}", time);

    let mut safe: String = rendered
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();

    // Windows silently strips these, so a name ending in one resolves to a
    // different file than the one we checked for existence.
    safe.truncate(safe.trim_end_matches([' ', '.']).len());
    // Leave headroom for the extension and a " (nn)" collision suffix.
    safe.truncate(safe.char_indices().nth(120).map_or(safe.len(), |(i, _)| i));

    if safe.is_empty() {
        return "NNSR".to_owned();
    }
    let stem = safe.split('.').next().unwrap_or_default();
    if RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r)) {
        safe.insert(0, '_');
    }
    safe
}

/// First free `dir/stem.ext`, `dir/stem (2).ext`, ... Bounded so a permission
/// error on the directory cannot spin forever.
fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..1000)
        .map(|n| dir.join(format!("{stem} ({n}).{ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_placeholders() {
        let n = render_name("NNSR_{date}_{time}", "2026-08-06", "14-30-05");
        assert_eq!(n, "NNSR_2026-08-06_14-30-05");
    }

    #[test]
    fn template_cannot_escape_the_output_directory() {
        for evil in [
            r"..\..\Windows\System32\evil",
            "../../etc/passwd",
            r"C:\Windows\evil",
            "sub/dir/file",
        ] {
            let name = render_name(evil, "d", "t");
            let joined = Path::new(r"C:\out").join(format!("{name}.mp4"));
            assert_eq!(
                joined.parent(),
                Some(Path::new(r"C:\out")),
                "{evil:?} escaped to {joined:?}"
            );
        }
    }

    #[test]
    fn placeholder_values_cannot_inject_separators() {
        // Belt and braces: even if a stamp somehow contained a separator.
        let n = render_name("{date}", r"..\evil", "t");
        assert!(!n.contains('\\') && !n.contains('/'), "{n:?}");
    }

    #[test]
    fn rejects_empty_and_reserved_names() {
        assert_eq!(render_name("", "d", "t"), "NNSR");
        assert_eq!(render_name("   ", "d", "t"), "NNSR");
        assert_eq!(render_name("...", "d", "t"), "NNSR");
        assert_eq!(render_name("con", "d", "t"), "_con");
        assert_eq!(render_name("NUL.mp4", "d", "t"), "_NUL.mp4");
        assert_eq!(render_name("console", "d", "t"), "console");
    }

    #[test]
    fn trailing_dots_and_spaces_are_dropped() {
        assert_eq!(render_name("clip. . ", "d", "t"), "clip");
    }

    #[test]
    fn clamping_survives_a_hostile_config() {
        let sane = Region {
            x: 10,
            y: 10,
            w: 100,
            h: 100,
        };
        assert_eq!(sane.clamped_to(1920, 1080), Some(sane));

        // Off the display entirely.
        assert_eq!(Region { x: 5000, ..sane }.clamped_to(1920, 1080), None);

        // Hand-edited width chosen so x + w overflows u32.
        let hostile = Region {
            x: 100,
            y: 0,
            w: u32::MAX,
            h: 100,
        };
        let clamped = hostile.clamped_to(1920, 1080).expect("clamps, not panics");
        assert_eq!((clamped.w, clamped.h), (1820, 100));
    }

    #[test]
    fn bitrate_converts_to_bits_per_second() {
        let cfg = Config {
            bitrate_mbps: 12.0,
            ..Config::default()
        };
        assert_eq!(cfg.bitrate_bps(), 12_000_000);
    }
}
