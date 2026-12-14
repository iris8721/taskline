use super::{Pixels, bitmap, local};
use crate::shell::wide;
use std::{borrow::Cow, fs::File, io::Read, path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    },
    System::Environment::ExpandEnvironmentStringsW,
};

fn extension(path: &str, ext: &str) -> bool {
    path.get(path.len().saturating_sub(ext.len())..)
        .is_some_and(|s| s.eq_ignore_ascii_case(ext))
}

fn drive_root(path: &str) -> bool {
    path.len() <= 4096
        && matches!(
            path.as_bytes(),
            [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
        )
}

pub(super) fn candidate(path: &str) -> bool {
    drive_root(path) && (extension(path, ".exe") || extension(path, ".lnk"))
}

fn drive_path(path: &str) -> bool {
    drive_root(path)
        && !path[3..].contains(['/', ':', '"', '<', '>', '|', '?', '*', '%'])
        && !path.chars().any(char::is_control)
        && path[3..]
            .split('\\')
            .all(|s| !s.is_empty() && !s.ends_with(['.', ' ']))
}

fn expand(text: &str) -> Option<Cow<'_, str>> {
    if !text.contains('%') {
        return Some(Cow::Borrowed(text));
    }
    let source = wide(text);
    // SAFETY: The terminated source is retained for both calls. The required
    // capacity includes the terminator and may change between calls.
    unsafe {
        let len = ExpandEnvironmentStringsW(source.as_ptr(), null_mut(), 0);
        if !(2..=32768).contains(&len) {
            return None;
        }
        let mut dest = vec![0; len as usize];
        let written = ExpandEnvironmentStringsW(source.as_ptr(), dest.as_mut_ptr(), len);
        if !(2..=len).contains(&written) {
            return None;
        }
        String::from_utf16(&dest[..written as usize - 1])
            .ok()
            .map(Cow::Owned)
    }
}

fn command_path(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if let Some(quoted) = text.strip_prefix('"') {
        let (path, args) = quoted.split_once('"')?;
        return (args.is_empty() || args.starts_with(char::is_whitespace)).then_some(path);
    }
    text.match_indices([' ', '\t'])
        .map(|(end, _)| &text[..end])
        .chain([text])
        .find(|path| extension(path, ".exe") || extension(path, ".lnk"))
}

pub(crate) fn startup_icon_path(command: &str, folder: bool) -> Option<String> {
    if command.contains('\0') {
        return None;
    }
    let expanded;
    let path = if folder {
        command
    } else {
        expanded = expand(command)?;
        command_path(&expanded)?
    };
    let path = path.replace('/', "\\");
    (candidate(&path) && drive_path(&path) && local(&[path.as_bytes()[0] as u16, 58, 92]))
        .then_some(path)
}

fn checked(path: &str) -> Option<Vec<u16>> {
    if !drive_path(path) {
        return None;
    }
    let mut name = wide(path);
    if !local(&name) {
        return None;
    }
    // Do not descend through junctions, symbolic links or cloud placeholders.
    for end in 3..name.len() {
        if matches!(name[end], 0 | 92) {
            let separator = std::mem::take(&mut name[end]);
            // SAFETY: The prefix is a terminated, absolute fixed-drive path.
            let attr = unsafe { GetFileAttributesW(name.as_ptr()) };
            if attr == INVALID_FILE_ATTRIBUTES || attr & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
            name[end] = separator;
        }
    }
    Some(name)
}

fn resource(value: &str, index: i32) -> Option<Pixels> {
    let path = expand(value.trim_matches('"'))?;
    if ![".ico", ".exe", ".dll", ".icl"]
        .iter()
        .any(|ext| extension(&path, ext))
    {
        return None;
    }
    bitmap::extract(&checked(&path)?, index)
}

pub(super) fn file(path: &str) -> Option<Pixels> {
    let name = checked(path)?;
    if extension(path, ".exe") {
        return bitmap::extract(&name, 0);
    }
    if !extension(path, ".lnk") {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(1 << 20)
        .read_to_end(&mut data)
        .ok()?;
    let link = shortcut(&data)?;
    if let Some(icon) = link.icon
        && let Some(pixels) = resource(&icon, link.index)
    {
        return Some(pixels);
    }
    if let Some(target) = link.target
        && let Some(pixels) = resource(&target, 0)
    {
        return Some(pixels);
    }
    let relative = link.relative?;
    if relative.starts_with(['\\', '/']) || relative.contains([':', '%']) {
        return None;
    }
    let target = std::path::absolute(Path::new(path).parent()?.join(relative)).ok()?;
    resource(target.to_str()?, 0)
}

#[derive(Default)]
struct Shortcut {
    icon: Option<String>,
    index: i32,
    target: Option<String>,
    relative: Option<String>,
}

fn word(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*data.get(offset..)?.first_chunk()?))
}

fn text(bytes: &[u8], unicode: bool) -> Option<String> {
    if !unicode {
        let bytes = bytes.split(|&b| b == 0).next()?;
        return bytes
            .is_ascii()
            .then(|| String::from_utf8_lossy(bytes).into_owned());
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&v| u16::from_le_bytes(v))
        .take_while(|&v| v != 0);
    char::decode_utf16(units).collect::<Result<_, _>>().ok()
}

// Read only MS-SHLLINK's local paths and icon metadata. Shell link resolution
// can contact a remote target or activate a handler even for a local .lnk.
fn shortcut(data: &[u8]) -> Option<Shortcut> {
    const HEADER: &[u8] = b"\x4c\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46";
    if !data.starts_with(HEADER) {
        return None;
    }
    let flags = word(data, 0x14)?;
    let mut link = Shortcut {
        index: word(data, 0x38)? as i32,
        ..Default::default()
    };
    let mut rest = data.get(0x4c..)?;
    if flags & 1 != 0 {
        let len = u16::from_le_bytes(*rest.first_chunk()?) as usize;
        rest = rest.get(2 + len..)?;
    }
    if flags & 2 != 0 {
        let (info, tail) = rest.split_at_checked(word(rest, 0)? as usize)?;
        rest = tail;
        if word(info, 8)? & 1 != 0 {
            let unicode = word(info, 4)? >= 0x24 && word(info, 0x1c)? != 0;
            let base = word(info, if unicode { 0x1c } else { 0x10 })? as usize;
            let suffix = word(info, if unicode { 0x20 } else { 0x18 })? as usize;
            if let Some(mut path) = text(info.get(base..)?, unicode) {
                if suffix != 0 {
                    path.push_str(&text(info.get(suffix..)?, unicode)?);
                }
                link.target = Some(path);
            }
        }
    }
    let unicode = flags & 0x80 != 0;
    for flag in [4, 8, 16, 32, 64] {
        if flags & flag != 0 {
            let count = u16::from_le_bytes(*rest.first_chunk()?) as usize;
            let bytes = if unicode { count * 2 } else { count };
            let (value, tail) = rest.get(2..)?.split_at_checked(bytes)?;
            rest = tail;
            match flag {
                8 => link.relative = text(value, unicode),
                64 => link.icon = text(value, unicode),
                _ => {}
            }
        }
    }
    while let Some(size) = word(rest, 0).filter(|&n| n >= 8) {
        let (block, tail) = rest.split_at_checked(size as usize)?;
        rest = tail;
        if size == 0x314 {
            match word(block, 4)? {
                0xa0000001 => link.target = text(&block[268..], true),
                0xa0000007 => link.icon = text(&block[268..], true),
                _ => {}
            }
        }
    }
    Some(link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_paths_preserve_spaces_without_using_command_arguments() {
        let dir = std::env::var("SystemRoot").unwrap();
        let exe = format!(r"{dir}\Tools and Apps\Launcher.EXE");
        for command in [
            format!(r#"  "{exe}" /start"#),
            format!(r"{exe} --other C:\Ignored.exe"),
            r"%SystemRoot%\Tools and Apps\Launcher.EXE /quiet".to_owned(),
        ] {
            assert_eq!(
                startup_icon_path(&command, false).as_deref(),
                Some(exe.as_str())
            );
        }
        let link = format!(r"{dir}\Tool.exe updater.lnk");
        assert_eq!(startup_icon_path(&link, true), Some(link));
    }

    #[test]
    fn remote_paths_devices_and_non_programs_are_not_startup_icons() {
        for command in [
            r"\\server\dir\app.exe",
            r"\\?\C:\App.exe",
            r"C:\tool.exe:alternate.exe",
            r"C:\..\Tool.exe",
            r"cmd /c C:\App.exe",
            r#""C:\script.cmd" C:\App.exe"#,
            r#""C:\unclosed.exe"#,
            r"C:\link.url",
        ] {
            assert_eq!(startup_icon_path(command, false), None);
        }
    }

    #[test]
    fn local_link_uses_its_path_suffix_and_checks_offsets() {
        let mut bytes = vec![0; 0x4c + 0x1c];
        bytes[..20].copy_from_slice(b"\x4c\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46");
        bytes[0x14] = 2;
        bytes.extend(b"C:\\Local Apps\\\0Launcher.exe\0");
        let info = &mut bytes[0x4c..];
        info[0] = info.len() as u8;
        info[4] = 0x1c;
        info[8] = 1;
        info[0x10] = 0x1c;
        info[0x18] = 0x1c + 15;
        let link = shortcut(&bytes).unwrap();
        assert_eq!(link.target.as_deref(), Some(r"C:\Local Apps\Launcher.exe"));
        bytes[0x4c + 0x18] = 255;
        assert!(shortcut(&bytes).is_none());
    }

    #[test]
    fn reads_explicit_unicode_icon_and_signed_index_not_shortcut_arguments() {
        let mut bytes = vec![0; 0x4c];
        bytes[..20].copy_from_slice(b"\x4c\0\0\0\x01\x14\x02\0\0\0\0\0\xc0\0\0\0\0\0\0\x46");
        bytes[0x14] = 0xe8;
        bytes[0x38..0x3c].copy_from_slice(&(-14i32).to_le_bytes());
        let icon = r"C:\Program Files\日本語\art.dll";
        for s in [r"..\app.exe", r"\\remote\untrusted.exe", icon] {
            bytes.extend((s.encode_utf16().count() as u16).to_le_bytes());
            bytes.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        }
        let link = shortcut(&bytes).unwrap();
        assert_eq!(link.index, -14);
        assert_eq!(link.icon.as_deref(), Some(icon));
        assert_eq!(link.relative.as_deref(), Some(r"..\app.exe"));
        bytes.pop();
        assert!(shortcut(&bytes).is_none());
    }
}
