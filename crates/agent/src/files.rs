//! Files the viewer sends, and text from the viewer made safe to show. The viewer
//! chooses the name, so it is hostile: it is reduced to a plain base name, and a file
//! is written under a random temporary name, checked, marked as downloaded from the
//! internet, and only then given its final name, never replacing an existing file.
//! Nothing here opens or runs a received file.

use crate::platform::{FromUi, ToUi};
use farsight_proto::{MAX_FILE_SIZE, random_bytes};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Files received at once.
pub const MAX_OPEN: usize = 4;
/// Bytes between acknowledgements.
pub const ACK_EVERY: u64 = 1024 * 1024;
/// Longest final name in UTF-16 units. NTFS allows 255; this leaves room for " (999)".
const MAX_NAME: usize = 200;
const TEMP_SUFFIX: &str = ".farsight-part";

/// Text to show on one line: control and bidirectional formatting characters removed,
/// at most `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let s: String = s.chars().filter(|&c| !hidden(c)).take(max).collect();
    s.trim().to_string()
}

/// Characters that break a line or change how the text around them is displayed,
/// for example U+202E, which shows `txt.exe` as `exe.txt`.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
        )
        || ('\u{202A}'..='\u{202E}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// A file name that is safe to create in one fixed folder on Windows.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut s: String = base
        .chars()
        .filter(|&c| !hidden(c))
        .map(|c| if "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    if s.encode_utf16().count() > MAX_NAME {
        let (stem, ext) = match split_ext(&s) {
            (stem, ext) if ext.chars().count() <= 16 => (stem, ext),
            _ => (s.as_str(), ""),
        };
        let room = MAX_NAME - ext.encode_utf16().count();
        let mut stem = stem.to_string();
        while stem.encode_utf16().count() > room {
            stem.pop();
        }
        s = stem + ext;
    }
    let s = s.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    let s = if s.is_empty() { "file" } else { s };
    if reserved(s) {
        format!("_{s}")
    } else {
        s.to_string()
    }
}

/// Windows device names, which stay devices whatever extension follows them.
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    matches!(prefix.as_str(), "COM" | "LPT")
        && chars.next().is_none()
        && digit.is_some_and(|d| d.is_ascii_digit() || "¹²³".contains(d))
}

/// `("report", ".pdf")`. A leading dot is part of the stem.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// The `n`th name to try: `report.pdf`, then `report (2).pdf`.
fn numbered(name: &str, n: u32) -> String {
    if n == 1 {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    format!("{stem} ({n}){ext}")
}

/// `Downloads\Farsight` of the user this process runs as.
#[cfg(windows)]
pub fn downloads() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the returned string is read, then freed once with CoTaskMemFree.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None).ok()?;
        let dir = std::ffi::OsString::from_wide(p.as_wide());
        CoTaskMemFree(Some(p.0 as _));
        Some(PathBuf::from(dir).join("Farsight"))
    }
}

/// Marks a file as downloaded from the internet, so Windows warns before it runs.
#[cfg(windows)]
fn mark_web(path: &Path) -> io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n")
}
#[cfg(not(windows))]
fn mark_web(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Renames `from` to `to`, failing with `AlreadyExists` if `to` exists.
#[cfg(windows)]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    use windows::core::HSTRING;
    // SAFETY: both strings live for the call. No flags: an existing target is an error.
    unsafe { MoveFileExW(&HSTRING::from(from), &HSTRING::from(to), MOVE_FILE_FLAGS(0)) }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}
#[cfg(not(windows))]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

struct Transfer {
    name: String,
    size: u64,
    received: u64,
    acked: u64,
    tmp: PathBuf,
    file: Option<File>,
    hash: Sha256,
}

impl Drop for Transfer {
    /// Deletes the temporary file; after a successful rename there is none.
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.tmp);
    }
}

/// Receives files into one folder. Every unfinished file is deleted on cancel, error,
/// `SessionEnded` and drop.
pub struct Files {
    dir: Option<PathBuf>,
    open: HashMap<u32, Transfer>,
}

impl Files {
    /// `dir` is created when the first file arrives. With `None` every file fails.
    pub fn new(dir: Option<PathBuf>) -> Self {
        Files {
            dir,
            open: HashMap::new(),
        }
    }

    /// Takes the file messages and `SessionEnded`, ignores the rest, and returns the replies.
    pub fn handle(&mut self, msg: ToUi) -> Vec<FromUi> {
        match msg {
            ToUi::FileBegin { id, name, size } => self.begin(id, &name, size),
            ToUi::FileChunk { id, data } => self.chunk(id, &data),
            ToUi::FileEnd { id, sha256 } => self.end(id, &sha256),
            ToUi::FileCancel { id } => {
                self.open.remove(&id);
                vec![]
            }
            ToUi::SessionEnded => {
                self.open.clear();
                vec![]
            }
            _ => vec![],
        }
    }

    fn begin(&mut self, id: u32, name: &str, size: u64) -> Vec<FromUi> {
        let failed = vec![FromUi::FileDone { id, ok: false }];
        // A reused id fails both files.
        if self.open.remove(&id).is_some() || self.open.len() >= MAX_OPEN || size > MAX_FILE_SIZE {
            return failed;
        }
        let Some(dir) = &self.dir else { return failed };
        let created = fs::create_dir_all(dir).and_then(|()| {
            // Canonical form is a `\\?\` path on Windows, so long paths work.
            let dir = fs::canonicalize(dir)?;
            let tmp = dir.join(hex(&random_bytes::<8>()) + TEMP_SUFFIX);
            let file = File::options().write(true).create_new(true).open(&tmp)?;
            Ok((tmp, file))
        });
        let Ok((tmp, file)) = created else {
            return failed;
        };
        let t = Transfer {
            name: safe_name(name),
            size,
            received: 0,
            acked: 0,
            tmp,
            file: Some(file),
            hash: Sha256::new(),
        };
        // Marked before any data arrives, so no name of this file is ever unmarked.
        if mark_web(&t.tmp).is_err() {
            return failed;
        }
        self.open.insert(id, t);
        vec![]
    }

    fn chunk(&mut self, id: u32, data: &[u8]) -> Vec<FromUi> {
        // Chunks still in flight after a cancel or failure are dropped.
        let Some(t) = self.open.get_mut(&id) else {
            return vec![];
        };
        let len = data.len() as u64;
        let wrote = t.received + len <= t.size
            && t.file.as_mut().is_some_and(|f| f.write_all(data).is_ok());
        if !wrote {
            // Too much data, or the disk is full: only this file fails.
            self.open.remove(&id);
            return vec![FromUi::FileDone { id, ok: false }];
        }
        t.hash.update(data);
        t.received += len;
        if t.received - t.acked >= ACK_EVERY || t.received == t.size {
            t.acked = t.received;
            return vec![FromUi::FileAck {
                id,
                received: t.received,
            }];
        }
        vec![]
    }

    fn end(&mut self, id: u32, sha256: &str) -> Vec<FromUi> {
        let Some(mut t) = self.open.remove(&id) else {
            return vec![];
        };
        let mut out = vec![];
        if t.size == 0 {
            out.push(FromUi::FileAck { id, received: 0 });
        }
        let digest = hex(&std::mem::take(&mut t.hash).finalize());
        let ok = t.received == t.size
            && digest.eq_ignore_ascii_case(sha256)
            && t.file.take().is_some_and(|f| f.sync_all().is_ok())
            && self.publish(&t).is_ok();
        out.push(FromUi::FileDone { id, ok });
        out
    }

    /// Gives the checked file its final name: the first of `name`, `name (2)`, ... that is free.
    fn publish(&self, t: &Transfer) -> io::Result<()> {
        let dir = t.tmp.parent().unwrap_or(Path::new("."));
        for n in 1..=999 {
            match rename_new(&t.tmp, &dir.join(numbered(&t.name, n))) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                r => return r,
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let cases = [
            ("report.pdf", "report.pdf"),
            ("../../etc/passwd", "passwd"),
            ("C:\\Windows\\evil.dll", "evil.dll"),
            ("a/b\\c.txt", "c.txt"),
            ("file.txt:Zone.Identifier", "file.txt_Zone.Identifier"),
            ("C:", "C_"),
            ("what?<>|\"*.txt", "what______.txt"),
            ("photo\u{202E}gpj.exe", "photogpj.exe"),
            ("bell\u{7}\ttab\n.txt", "belltab.txt"),
            ("trailing. . .", "trailing"),
            ("  spaced  ", "spaced"),
            ("..", "file"),
            ("", "file"),
            ("dir/", "file"),
            (".hidden", ".hidden"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("Com1.tar.gz", "_Com1.tar.gz"),
            ("LPT¹", "_LPT¹"),
            ("aux .txt", "_aux .txt"),
            ("conin$", "_conin$"),
            ("COM10.txt", "COM10.txt"),
            ("console.txt", "console.txt"),
        ];
        for (input, want) in cases {
            assert_eq!(safe_name(input), want, "{input:?}");
        }
        let long = format!("{}.pdf", "é".repeat(300));
        let s = safe_name(&long);
        assert!(
            s.ends_with(".pdf") && s.encode_utf16().count() == MAX_NAME,
            "{s}"
        );
        let long = "x".repeat(250) + "." + &"y".repeat(40);
        assert_eq!(safe_name(&long).encode_utf16().count(), MAX_NAME);
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered(".env", 3), ".env (3)");
    }

    #[test]
    fn labels() {
        assert_eq!(one_line("Ann\r\n\u{2067}Admin\u{2069}  ", 64), "AnnAdmin");
        assert_eq!(one_line(&"x".repeat(100), 64).len(), 64);
        assert_eq!(one_line("\u{0}\u{1b}[31m", 64), "[31m");
    }

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn temp_dir() -> TempDir {
        TempDir(std::env::temp_dir().join(format!("farsight-test-{}", hex(&random_bytes::<8>()))))
    }
    fn listing(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .map(|r| {
                r.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
    fn sha(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }
    fn send(f: &mut Files, id: u32, data: &[u8]) -> Vec<FromUi> {
        data.chunks(farsight_proto::FILE_CHUNK)
            .flat_map(|c| {
                f.handle(ToUi::FileChunk {
                    id,
                    data: c.to_vec(),
                })
            })
            .collect()
    }
    fn begin(f: &mut Files, id: u32, name: &str, size: usize) -> Vec<FromUi> {
        f.handle(ToUi::FileBegin {
            id,
            name: name.into(),
            size: size as u64,
        })
    }

    #[test]
    fn transfers() {
        let tmp = temp_dir();
        let dir = tmp.0.join("Farsight");
        let mut f = Files::new(Some(dir.clone()));
        let data: Vec<u8> = (0..2_500_000u32).map(|i| i as u8).collect();

        // Acknowledged every MiB and at the end, then saved under the cleaned name.
        assert!(begin(&mut f, 1, "../x.bin", data.len()).is_empty());
        let acks = send(&mut f, 1, &data);
        let want: Vec<FromUi> = [1 << 20, 2 << 20, data.len() as u64]
            .map(|received| FromUi::FileAck { id: 1, received })
            .into();
        assert!(acks == want);
        assert!(
            f.handle(ToUi::FileEnd {
                id: 1,
                sha256: sha(&data)
            }) == [FromUi::FileDone { id: 1, ok: true }]
        );
        assert_eq!(fs::read(dir.join("x.bin")).unwrap(), data);
        #[cfg(windows)]
        {
            let mark = format!("{}:Zone.Identifier", dir.join("x.bin").display());
            assert!(fs::read_to_string(mark).unwrap().contains("ZoneId=3"));
        }

        // The same name again is not overwritten.
        begin(&mut f, 2, "x.bin", 3);
        send(&mut f, 2, b"abc");
        assert!(
            f.handle(ToUi::FileEnd {
                id: 2,
                sha256: sha(b"abc")
            }) == [FromUi::FileDone { id: 2, ok: true }]
        );
        assert_eq!(fs::read(dir.join("x (2).bin")).unwrap(), b"abc");
        assert_eq!(fs::read(dir.join("x.bin")).unwrap(), data);

        // A wrong hash, too much data, and a cancel leave nothing behind.
        begin(&mut f, 3, "bad.txt", 3);
        send(&mut f, 3, b"abc");
        assert!(
            f.handle(ToUi::FileEnd {
                id: 3,
                sha256: sha(b"abd")
            }) == [FromUi::FileDone { id: 3, ok: false }]
        );
        begin(&mut f, 4, "big.txt", 2);
        assert!(send(&mut f, 4, b"abc") == [FromUi::FileDone { id: 4, ok: false }]);
        assert!(
            send(&mut f, 4, b"a").is_empty(),
            "chunks after a failure are ignored"
        );
        begin(&mut f, 5, "gone.txt", 10);
        send(&mut f, 5, b"abc");
        f.handle(ToUi::FileCancel { id: 5 });
        assert!(
            f.handle(ToUi::FileEnd {
                id: 5,
                sha256: sha(b"abc")
            })
            .is_empty()
        );
        // Short of the declared size fails.
        begin(&mut f, 6, "short.txt", 10);
        send(&mut f, 6, b"abc");
        assert!(
            f.handle(ToUi::FileEnd {
                id: 6,
                sha256: sha(b"abc")
            }) == [FromUi::FileDone { id: 6, ok: false }]
        );
        assert_eq!(listing(&dir), ["x (2).bin", "x.bin"]);

        // An empty file is acknowledged at the end.
        begin(&mut f, 7, "empty", 0);
        let done = f.handle(ToUi::FileEnd {
            id: 7,
            sha256: sha(b""),
        });
        assert!(
            done == [
                FromUi::FileAck { id: 7, received: 0 },
                FromUi::FileDone { id: 7, ok: true }
            ]
        );

        // At most four at once; a reused id fails; the session end deletes partial files.
        for id in 10..14 {
            assert!(begin(&mut f, id, "p", 10).is_empty());
            send(&mut f, id, b"abc");
        }
        assert!(begin(&mut f, 14, "p", 10) == [FromUi::FileDone { id: 14, ok: false }]);
        assert!(begin(&mut f, 13, "p", 10) == [FromUi::FileDone { id: 13, ok: false }]);
        assert_eq!(listing(&dir).len(), 3 + 3);
        f.handle(ToUi::SessionEnded);
        assert_eq!(listing(&dir), ["empty", "x (2).bin", "x.bin"]);

        // Dropping deletes partial files too.
        begin(&mut f, 20, "p", 10);
        drop(f);
        assert_eq!(listing(&dir).len(), 3);

        // No folder: every file fails.
        let mut none = Files::new(None);
        assert!(begin(&mut none, 1, "a", 1) == [FromUi::FileDone { id: 1, ok: false }]);
    }
}
