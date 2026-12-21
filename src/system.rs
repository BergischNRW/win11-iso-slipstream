//! Externe Prozesse (DISM, PowerShell), ISO einbinden und Dateien kopieren.

use crate::job::JobCtx;
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

pub struct Output {
    pub code: i32,
    pub lines: Vec<String>,
}

pub fn ensure_windows() -> Result<()> {
    if cfg!(windows) {
        Ok(())
    } else {
        bail!("Diese Funktion benötigt Windows (DISM und Mount-DiskImage).")
    }
}

/// Voller Pfad eines Windows-Systemprogramms (relativ zu `%SystemRoot%\System32`).
///
/// Wichtig, weil das Programm mit Administratorrechten läuft: Bei einem bloßen Namen wie
/// `dism.exe` durchsucht Windows zuerst den Ordner der laufenden exe. Eine dort abgelegte fremde
/// Datei gleichen Namens würde sonst mit Adminrechten gestartet.
pub fn system_exe(rel: &str) -> String {
    system_root()
        .join("System32")
        .join(rel)
        .display()
        .to_string()
}

/// `%SystemRoot%`, ersatzweise `C:\Windows`.
fn system_root() -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
}

/// Legt einen neuen, eigenen Ordner unter `%SystemRoot%\Temp` an, den nur SYSTEM und
/// Administratoren ändern dürfen ([`create_locked_dir`]). Dort können Benutzer zwar eigene
/// Einträge anlegen, fremde aber weder umbenennen noch löschen; ein vorab angelegter Name wird
/// übersprungen.
pub fn private_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = system_root().join("Temp");
    for n in 0..100 {
        let dir = base.join(format!("{prefix}-{}-{n}", std::process::id()));
        if create_locked_dir(&dir)? {
            return Ok(dir);
        }
    }
    bail!("Kein freier Ordnername für {prefix} in {}", base.display())
}

/// PowerShell 5.1 (Bestandteil von Windows).
pub fn powershell_exe() -> String {
    system_exe(r"WindowsPowerShell\v1.0\powershell.exe")
}

/// Startet ein Programm, streamt die Ausgabe ins Protokoll und liefert Exit-Code und Zeilen.
///
/// `raw` sind fertig gequotete Argumente (Windows: unverändert an die Kommandozeile),
/// so lassen sich DISM-Parameter in der dokumentierten Form `/Key:"Pfad"` übergeben.
pub fn run(ctx: &JobCtx, program: &str, raw: &[String], log_output: bool) -> Result<Output> {
    ctx.log(format!("> {} {}", program, raw.join(" ")));
    exec(ctx, program, raw, log_output)
}

/// Wie [`run`], aber ohne die Befehlszeile zu protokollieren (der Aufrufer protokolliert selbst).
/// Liest blockierend bis zum Ende – der Prozess wird nie beendet (DISM!).
fn exec(ctx: &JobCtx, program: &str, raw: &[String], log_output: bool) -> Result<Output> {
    let (mut child, err_thread) = spawn_piped(program, raw)?;
    let mut stdout = child.stdout.take().expect("stdout");
    let mut lines = Vec::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stdout.read(&mut buf)?;
        if n == 0 {
            break;
        }
        split_lines(ctx, &buf[..n], &mut pending, &mut lines, log_output);
    }
    flush_line(ctx, &mut pending, &mut lines, log_output);
    let code = finish(ctx, &mut child, err_thread)?;
    Ok(Output { code, lines })
}

/// Wie [`run`], aber ohne Protokollierung jeder Zeile und mit Abbruch: Bei „Abbrechen“ wird der
/// Prozess beendet (nur für Downloads – DISM darf nie hart beendet werden).
pub fn run_killable(ctx: &JobCtx, program: &str, raw: &[String]) -> Result<Output> {
    ctx.log(format!("> {} {}", program, raw.join(" ")));
    exec_killable(ctx, program, raw)
}

fn exec_killable(ctx: &JobCtx, program: &str, raw: &[String]) -> Result<Output> {
    let (mut child, err_thread) = spawn_piped(program, raw)?;
    let mut stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut lines = Vec::new();
    let mut pending = Vec::new();
    let mut killed = false;
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(chunk) => split_lines(ctx, &chunk, &mut pending, &mut lines, false),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if !killed && ctx.is_cancelled() {
            ctx.log(format!("Abbruch – {program} wird beendet"));
            let _ = child.kill();
            killed = true;
        }
    }
    flush_line(ctx, &mut pending, &mut lines, false);
    let code = finish(ctx, &mut child, err_thread)?;
    if killed {
        bail!("Vom Benutzer abgebrochen");
    }
    Ok(Output { code, lines })
}

/// Startet dieses Programm erneut als Hilfsprozess (z. B. `dism-api …`) und reicht jede Zeile
/// seiner Ausgabe an `on_line` weiter. Bei „Abbrechen“ bekommt der Hilfsprozess eine Zeile auf stdin
/// (er entscheidet selbst, wann er aufhört) – beendet wird er nie. Aufräumschritte (Verwerfen,
/// Speichern) laufen mit `cancellable = false`: Das Abbruch-Flag bleibt nach einem Abbruch gesetzt
/// und würde sie sonst sofort mit abbrechen. Liefert den Exit-Code.
pub fn run_helper(
    ctx: &JobCtx,
    args: &[std::ffi::OsString],
    cancellable: bool,
    on_line: &mut dyn FnMut(&str),
) -> Result<i32> {
    let exe = std::env::current_exe().context("Pfad des eigenen Programms nicht ermittelbar")?;
    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Hilfsprozess {} konnte nicht gestartet werden",
            exe.display()
        )
    })?;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let err_thread = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        s
    });
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut pending = Vec::new();
    let mut emit = |pending: &mut Vec<u8>| {
        if !pending.is_empty() {
            on_line(String::from_utf8_lossy(pending).trim_end());
            pending.clear();
        }
    };
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(chunk) => {
                for &b in &chunk {
                    if b == b'\r' || b == b'\n' {
                        emit(&mut pending);
                    } else {
                        pending.push(b);
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if cancellable
            && ctx.is_cancelled()
            && let Some(mut s) = stdin.take()
        {
            ctx.log(
                "Abbruch angefordert – DISM hört auf, sobald der laufende Schritt es zulässt \
                 (ein Update kann je nach Phase noch bis zum Ende laufen)",
            );
            let _ = s.write_all(b"abbrechen\n");
        }
    }
    emit(&mut pending);
    drop(stdin);
    finish(ctx, &mut child, err_thread)
}

/// Akzentfarben des Systems (`AccentPalette`, 8 × RGBA: Light3, Light2, Light1, Akzent, Dark1,
/// Dark2, Dark3, Reserve) – so färbt auch Windows 11 seine Bedienelemente. `None` ohne Windows
/// oder wenn der Wert fehlt.
#[cfg(windows)]
pub fn accent_palette() -> Option<[[u8; 4]; 8]> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u8,
            size: *mut u32,
        ) -> i32;
    }
    const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
    const RRF_RT_REG_BINARY: u32 = 0x8;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent");
    let value = wide("AccentPalette");
    let mut buf = [0u8; 32];
    let mut size = buf.len() as u32;
    // SAFETY: nullterminierte Namen, Puffergröße in `size`
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    if rc != 0 || size != 32 {
        return None;
    }
    let (chunks, _) = buf.as_chunks::<4>();
    let mut out = [[0u8; 4]; 8];
    out.copy_from_slice(chunks);
    Some(out)
}

#[cfg(not(windows))]
pub fn accent_palette() -> Option<[[u8; 4]; 8]> {
    None
}

/// Liest einen Wert unter `HKEY_LOCAL_MACHINE` (64-Bit-Ansicht) in `buf`; liefert die Länge in Bytes.
#[cfg(windows)]
fn reg_get_hklm(subkey: &str, value: &str, flags: u32, buf: &mut [u8]) -> Option<usize> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u8,
            size: *mut u32,
        ) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const RRF_SUBKEY_WOW6464KEY: u32 = 0x0001_0000;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (subkey, value) = (wide(subkey), wide(value));
    let mut size = u32::try_from(buf.len()).ok()?;
    // SAFETY: nullterminierte Namen, Puffergröße in `size`
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            flags | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut size,
        )
    };
    (rc == 0).then_some(size as usize)
}

/// Zeichenkette (REG_SZ) unter `HKEY_LOCAL_MACHINE\<subkey>`; `None`, wenn sie fehlt.
#[cfg(windows)]
pub fn reg_string_hklm(subkey: &str, value: &str) -> Option<String> {
    const RRF_RT_REG_SZ: u32 = 0x2;
    let mut buf = vec![0u8; 8192];
    let len = reg_get_hklm(subkey, value, RRF_RT_REG_SZ, &mut buf)?;
    let wide: Vec<u16> = buf[..len.min(buf.len())]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16(&wide).ok()
}

#[cfg(not(windows))]
pub fn reg_string_hklm(_subkey: &str, _value: &str) -> Option<String> {
    None
}

/// DWORD unter `HKEY_LOCAL_MACHINE\<subkey>`; `None`, wenn er fehlt.
#[cfg(windows)]
pub fn reg_dword_hklm(subkey: &str, value: &str) -> Option<u32> {
    const RRF_RT_REG_DWORD: u32 = 0x10;
    let mut buf = [0u8; 4];
    let len = reg_get_hklm(subkey, value, RRF_RT_REG_DWORD, &mut buf)?;
    (len == 4).then(|| u32::from_le_bytes(buf))
}

#[cfg(not(windows))]
pub fn reg_dword_hklm(_subkey: &str, _value: &str) -> Option<u32> {
    None
}

/// Schreibt eine Zeichenkette (REG_SZ) unter `HKEY_LOCAL_MACHINE\<subkey>` (64-Bit-Ansicht, die
/// exe ist x64).
#[cfg(windows)]
pub fn reg_set_string_hklm(subkey: &str, value: &str, data: &str) -> Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegSetKeyValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            kind: u32,
            data: *const u8,
            size: u32,
        ) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const REG_SZ: u32 = 1;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (key, name, text) = (wide(subkey), wide(value), wide(data));
    // SAFETY: nullterminierte Namen; Daten samt Nullzeichen, Größe in Bytes
    let rc = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            text.as_ptr().cast(),
            (text.len() * 2) as u32,
        )
    };
    if rc != 0 {
        bail!(
            "Registry-Wert HKLM\\{subkey}\\{value} nicht schreibbar: {}",
            std::io::Error::from_raw_os_error(rc)
        );
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn reg_set_string_hklm(_subkey: &str, _value: &str, _data: &str) -> Result<()> {
    bail!("Registry nur unter Windows")
}

/// Löscht einen Wert unter `HKEY_LOCAL_MACHINE\<subkey>`; fehlt er, ist das kein Fehler.
#[cfg(windows)]
pub fn reg_delete_value_hklm(subkey: &str, value: &str) -> Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegDeleteKeyValueW(key: isize, subkey: *const u16, value: *const u16) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (key, name) = (wide(subkey), wide(value));
    // SAFETY: nullterminierte Namen
    let rc = unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr()) };
    if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
        bail!(
            "Registry-Wert HKLM\\{subkey}\\{value} nicht löschbar: {}",
            std::io::Error::from_raw_os_error(rc)
        );
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn reg_delete_value_hklm(_subkey: &str, _value: &str) -> Result<()> {
    Ok(())
}

/// `C:\ProgramData` über den bekannten Ordner `FOLDERID_ProgramData` (nicht über die
/// Umgebungsvariable, die ein Benutzer für sich umsetzen kann); ersatzweise `%ProgramData%`,
/// zuletzt `C:\ProgramData`.
#[cfg(windows)]
pub fn program_data_dir() -> PathBuf {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            id: *const Guid,
            flags: u32,
            token: isize,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(mem: *mut c_void);
    }
    // {62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}
    const FOLDERID_PROGRAM_DATA: Guid = Guid {
        data1: 0x62AB_5D82,
        data2: 0xFDC1,
        data3: 0x4DC3,
        data4: [0xA9, 0xDD, 0x07, 0x0D, 0x1D, 0x49, 0x5D, 0x97],
    };
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: gültige GUID, Ergebnis wird mit CoTaskMemFree freigegeben (laut Doku auch bei Fehler)
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_PROGRAM_DATA, 0, 0, &mut p) };
    let known = if hr >= 0 && !p.is_null() {
        // SAFETY: nullterminierte Zeichenkette von SHGetKnownFolderPath
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        // SAFETY: `len` Zeichen vor dem Nullzeichen
        let s = unsafe { std::slice::from_raw_parts(p, len) };
        Some(PathBuf::from(std::ffi::OsString::from_wide(s)))
    } else {
        None
    };
    // SAFETY: von SHGetKnownFolderPath angelegter Speicher (oder null)
    unsafe { CoTaskMemFree(p.cast()) };
    known
        .filter(|k| !k.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("ProgramData")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

#[cfg(not(windows))]
pub fn program_data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
}

/// Rechte des Datenordners: Besitzer Administratoren, Vollzugriff nur für SYSTEM und
/// Administratoren, Vererbung von `C:\ProgramData` getrennt (`P`), an Unterordner und Dateien
/// weitergegeben (`OICI`). Gilt auch für Unterordner, die das Programm anlegt oder zurücksetzt.
#[cfg_attr(not(windows), allow(dead_code))]
pub const DATA_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Rechte einer Datei im Datenordner, wenn sie zurückgesetzt werden muss (wie [`DATA_DIR_SDDL`],
/// ohne Vererbung).
#[cfg_attr(not(windows), allow(dead_code))]
pub const DATA_FILE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// Besitzer, die ein vorhandener Datenordner haben darf: SYSTEM (S-1-5-18) oder
/// Administratoren (S-1-5-32-544).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn trusted_owner(sid: &str) -> bool {
    matches!(sid, "S-1-5-18" | "S-1-5-32-544")
}

/// Eintrag einer DACL, soweit ihn [`dacl_locked`] braucht.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct Ace {
    /// `ACCESS_ALLOWED_ACE_TYPE` = 0, `ACCESS_DENIED_ACE_TYPE` = 1, alles andere zählt als fremd
    pub kind: u8,
    /// `OBJECT_INHERIT_ACE` 0x1, `CONTAINER_INHERIT_ACE` 0x2, `INHERIT_ONLY_ACE` 0x8, …
    pub flags: u8,
    pub mask: u32,
    /// SID als Text (`S-1-5-18`); leer, wenn nicht lesbar
    pub sid: String,
}

/// Ist die DACL so eng wie die des Datenordners? Erlauben dürfen nur SYSTEM und Administratoren
/// (Verweigern ist immer unkritisch), und beide brauchen Vollzugriff auf das Objekt selbst, bei
/// Ordnern auch vererbt an Unterordner und Dateien. Ob die Einträge geerbt oder eigene sind, spielt
/// keine Rolle.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn dacl_locked(aces: &[Ace], is_dir: bool) -> bool {
    const ALLOWED: u8 = 0;
    const DENIED: u8 = 1;
    const OBJECT_CONTAINER_INHERIT: u8 = 0x3;
    const INHERIT_ONLY: u8 = 0x8;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const GENERIC_ALL: u32 = 0x1000_0000;
    let only_trusted = aces
        .iter()
        .all(|a| a.kind == DENIED || (a.kind == ALLOWED && trusted_owner(&a.sid)));
    let full = |sid: &str| {
        aces.iter().any(|a| {
            a.kind == ALLOWED
                && a.sid == sid
                && (a.mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS || a.mask & GENERIC_ALL != 0)
                && a.flags & INHERIT_ONLY == 0
                && (!is_dir || a.flags & OBJECT_CONTAINER_INHERIT == OBJECT_CONTAINER_INHERIT)
        })
    };
    only_trusted && full("S-1-5-18") && full("S-1-5-32-544")
}

/// Legt den Datenordner unter `%ProgramData%` sicher an bzw. prüft ihn, dazu die Unterordner
/// `subdirs` (Name, bei einer Abweichung samt Inhalt zurücksetzen).
///
/// Unter `C:\ProgramData` dürfen normale Benutzer Ordner anlegen und bekommen darin Vollzugriff.
/// Deshalb:
/// - Fehlende Ordner entstehen mit `CreateDirectoryW` direkt mit den Rechten aus
///   [`DATA_DIR_SDDL`] (keine Lücke zwischen Anlegen und Rechte-Setzen).
/// - Vorhandene Ordner werden einmal über ein Handle geöffnet, ohne einem Verknüpfungspunkt zu
///   folgen und ohne Freigabe zum Löschen; Prüfen und Setzen laufen über dieses Handle. So lässt
///   sich der Eintrag dazwischen nicht gegen eine Junction tauschen.
/// - Ein Verknüpfungspunkt (Junction, symbolische Verknüpfung) oder ein Besitzer außer SYSTEM und
///   Administratoren führt zum Abbruch – der Ordner wird nicht benutzt.
/// - Besitzer und Rechte werden nur gesetzt, wenn sie abweichen (kein Durchlauf des ganzen Baums bei
///   jedem Start). Weicht der Datenordner ab, werden alle Unterordner zurückgesetzt, weil das Setzen
///   über ein Handle die Rechte nicht an vorhandene Unterobjekte weitergibt; mit `true` in
///   `subdirs` samt Inhalt. Der Arbeitsordner (`false`) wird nur selbst zurückgesetzt, weil darin
///   ein eingebundenes Abbild liegen kann. Dateien mit mehreren Namen (harte Verknüpfungen) werden
///   dabei nicht verändert, nur ihr Name im Datenordner wird entfernt.
///
/// Liefert Protokollzeilen (Rücksetzungen); ohne Abweichung ist die Liste leer.
#[cfg(windows)]
pub fn secure_data_dir(dir: &Path, subdirs: &[(&str, bool)]) -> Result<Vec<String>> {
    let mut log = Vec::new();
    acl::secure_data_dir(dir, subdirs, &mut log)?;
    Ok(log)
}

#[cfg(not(windows))]
pub fn secure_data_dir(_dir: &Path, _subdirs: &[(&str, bool)]) -> Result<Vec<String>> {
    bail!("Der Datenordner unter ProgramData wird nur unter Windows genutzt")
}

/// Legt `dir` mit den Rechten aus [`DATA_DIR_SDDL`] an (nur SYSTEM und Administratoren).
/// `Ok(false)`: Den Eintrag gibt es schon – er ist dann nicht von diesem Aufruf und muss als fremd
/// gelten.
#[cfg(windows)]
pub fn create_locked_dir(dir: &Path) -> Result<bool> {
    acl::create_locked_dir(dir)
}

#[cfg(not(windows))]
pub fn create_locked_dir(dir: &Path) -> Result<bool> {
    match fs::create_dir(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("Kann {} nicht anlegen", dir.display())),
    }
}

/// Rechte und Besitzer über Handles (nur Windows), siehe [`secure_data_dir`].
#[cfg(windows)]
mod acl {
    use super::{Ace, DATA_DIR_SDDL, DATA_FILE_SDDL, dacl_locked, trusted_owner};
    use anyhow::{Context, Result, bail};
    use std::ffi::c_void;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null_mut;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            sd: *mut c_void,
            present: *mut i32,
            dacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorOwner(
            sd: *mut c_void,
            owner: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetSecurityDescriptorControl(
            sd: *mut c_void,
            control: *mut u16,
            revision: *mut u32,
        ) -> i32;
        fn GetSecurityInfo(
            handle: isize,
            object_type: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
        fn SetSecurityInfo(
            handle: isize,
            object_type: u32,
            info: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
        fn GetAce(acl: *mut c_void, index: u32, ace: *mut *mut c_void) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateDirectoryW(path: *const u16, sa: *const SecurityAttributes) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *const c_void,
            disposition: u32,
            flags: u32,
            template: isize,
        ) -> isize;
        /// `info` = BY_HANDLE_FILE_INFORMATION (13 × DWORD)
        fn GetFileInformationByHandle(handle: isize, info: *mut [u32; 13]) -> i32;
        fn CloseHandle(handle: isize) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    const SDDL_REVISION_1: u32 = 1;
    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x1;
    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const ERROR_ALREADY_EXISTS: i32 = 183;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const INVALID_HANDLE_VALUE: isize = -1;

    /// Gibt mit LocalAlloc angelegten Speicher frei (Sicherheitsbeschreibung, SID-Text).
    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Speicher stammt von einer Funktion, die LocalFree verlangt
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// Offenes Handle, wird beim Verlassen geschlossen.
    struct Handle(isize);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: gültiges Handle aus CreateFileW, nur hier geschlossen
            unsafe { CloseHandle(self.0) };
        }
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// Sicherheitsbeschreibung aus SDDL.
    fn descriptor(sddl: &str) -> Result<Local> {
        let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut raw = null_mut();
        // SAFETY: nullterminierte SDDL, Ergebnis wird über `Local` freigegeben
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut raw,
                null_mut(),
            )
        };
        if ok == 0 {
            bail!(
                "Sicherheitsbeschreibung {sddl} nicht erzeugbar: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(Local(raw))
    }

    pub fn create_locked_dir(dir: &Path) -> Result<bool> {
        let sd = descriptor(DATA_DIR_SDDL)?;
        let sa = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: sd.0,
            inherit: 0,
        };
        let path = wide(dir);
        // SAFETY: nullterminierter Pfad, gültige Sicherheitsattribute
        if unsafe { CreateDirectoryW(path.as_ptr(), &sa) } != 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
            return Ok(false);
        }
        bail!("Kann {} nicht anlegen: {e}", dir.display())
    }

    /// Öffnet den Eintrag selbst – auch wenn er ein Verknüpfungspunkt ist, ohne ihm zu folgen –
    /// zum Lesen der Attribute und zum Lesen und Setzen der Rechte. Ohne `FILE_SHARE_DELETE`:
    /// Solange das Handle offen ist, lässt sich der Eintrag weder umbenennen noch löschen.
    fn open(path: &Path) -> Result<Handle> {
        let name = wide(path);
        // SAFETY: nullterminierter Pfad; keine Sicherheitsattribute, keine Vorlage
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            )
        };
        if h == INVALID_HANDLE_VALUE || h == 0 {
            bail!(
                "Kann {} nicht zur Prüfung öffnen: {}. Bitte den Eintrag von einem Administrator \
                 prüfen und gegebenenfalls löschen lassen.",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(Handle(h))
    }

    /// Zustand eines geöffneten Eintrags.
    struct Object {
        attrs: u32,
        links: u32,
        owner: String,
        protected: bool,
        /// `None`: keine DACL oder NULL-DACL (Vollzugriff für alle)
        aces: Option<Vec<Ace>>,
    }

    impl Object {
        fn is_dir(&self) -> bool {
            self.attrs & FILE_ATTRIBUTE_DIRECTORY != 0
        }
        fn is_reparse(&self) -> bool {
            self.attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
        }
        fn locked(&self) -> bool {
            self.aces
                .as_deref()
                .is_some_and(|a| dacl_locked(a, self.is_dir()))
        }
    }

    /// SID als Text (`S-1-5-32-544`); leer, wenn nicht umwandelbar.
    fn sid_text(sid: *mut c_void) -> String {
        if sid.is_null() {
            return String::new();
        }
        let mut raw = null_mut();
        // SAFETY: gültige SID; Text wird über `Local` freigegeben
        if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 {
            return String::new();
        }
        let text = Local(raw.cast());
        let p = text.0.cast::<u16>();
        // SAFETY: nullterminierte Zeichenkette von ConvertSidToStringSidW
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        // SAFETY: `len` Zeichen vor dem Nullzeichen
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }

    /// Einträge einer DACL (ACL-Kopf: AceCount ab Byte 4; ACE: Typ, Flags, Größe, Maske ab
    /// Byte 4, SID ab Byte 8 bei den Typen 0 und 1).
    ///
    /// # Safety
    /// `acl` zeigt auf eine gültige ACL.
    unsafe fn read_aces(acl: *mut c_void) -> Vec<Ace> {
        // SAFETY: ACL-Kopf ist 8 Bytes lang
        let count = unsafe { acl.cast::<u8>().add(4).cast::<u16>().read_unaligned() };
        (0..u32::from(count))
            .map(|i| {
                let mut ace = null_mut();
                // SAFETY: gültige ACL, Index kleiner AceCount
                if unsafe { GetAce(acl, i, &mut ace) } == 0 || ace.is_null() {
                    // Nicht lesbar: zählt als fremder Eintrag
                    return Ace {
                        kind: u8::MAX,
                        flags: 0,
                        mask: 0,
                        sid: String::new(),
                    };
                }
                let p = ace.cast::<u8>();
                // SAFETY: ACE-Kopf (4 Bytes) und Maske (4 Bytes) gehören zu jedem ACE
                let (kind, flags, mask) =
                    unsafe { (*p, *p.add(1), p.add(4).cast::<u32>().read_unaligned()) };
                let sid = if kind <= 1 {
                    // SAFETY: bei ACCESS_ALLOWED/ACCESS_DENIED folgt die SID ab Byte 8
                    sid_text(unsafe { p.add(8) }.cast())
                } else {
                    String::new()
                };
                Ace {
                    kind,
                    flags,
                    mask,
                    sid,
                }
            })
            .collect()
    }

    fn inspect(h: &Handle, path: &Path) -> Result<Object> {
        let mut info = [0u32; 13];
        // SAFETY: gültiges Handle, Puffer in der Größe von BY_HANDLE_FILE_INFORMATION
        if unsafe { GetFileInformationByHandle(h.0, &mut info) } == 0 {
            bail!(
                "Attribute von {} nicht lesbar: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        let (mut owner, mut dacl, mut raw_sd) = (null_mut(), null_mut(), null_mut());
        // SAFETY: gültiges Handle; Besitzer und DACL zeigen in die Beschreibung, die `Local` freigibt
        let rc = unsafe {
            GetSecurityInfo(
                h.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut raw_sd,
            )
        };
        let sd = Local(raw_sd);
        if rc != 0 {
            bail!(
                "Besitzer und Rechte von {} nicht lesbar: {}",
                path.display(),
                std::io::Error::from_raw_os_error(rc as i32)
            );
        }
        let (mut control, mut revision) = (0u16, 0u32);
        // SAFETY: gültige Beschreibung aus GetSecurityInfo
        let protected = unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) }
            != 0
            && control & SE_DACL_PROTECTED != 0;
        let aces = if dacl.is_null() {
            None
        } else {
            // SAFETY: DACL aus der gültigen Beschreibung `sd`
            Some(unsafe { read_aces(dacl) })
        };
        Ok(Object {
            attrs: info[0],
            links: info[10],
            owner: sid_text(owner),
            protected,
            aces,
        })
    }

    /// Setzt die geschützte DACL aus `sddl`, mit `owner` auch den Besitzer daraus.
    fn apply(h: &Handle, path: &Path, sddl: &str, owner: bool) -> Result<()> {
        let sd = descriptor(sddl)?;
        let (mut present, mut defaulted) = (0i32, 0i32);
        let (mut dacl, mut new_owner) = (null_mut(), null_mut());
        // SAFETY: gültige Beschreibung aus der SDDL; Zeiger zeigen in sie hinein
        let ok = unsafe {
            GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) != 0
                && GetSecurityDescriptorOwner(sd.0, &mut new_owner, &mut defaulted) != 0
        };
        if !ok || present == 0 || dacl.is_null() || new_owner.is_null() {
            bail!(
                "Sicherheitsbeschreibung für {} unvollständig",
                path.display()
            );
        }
        let mut info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        if owner {
            info |= OWNER_SECURITY_INFORMATION;
        }
        // SAFETY: gültiges Handle mit WRITE_DAC/WRITE_OWNER; Besitzer und DACL aus `sd`
        let rc = unsafe {
            SetSecurityInfo(
                h.0,
                SE_FILE_OBJECT,
                info,
                if owner { new_owner } else { null_mut() },
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if rc != 0 {
            bail!(
                "Rechte von {} lassen sich nicht setzen: {}",
                path.display(),
                std::io::Error::from_raw_os_error(rc as i32)
            );
        }
        Ok(())
    }

    fn untrusted_owner(path: &Path, sid: &str) -> anyhow::Error {
        let who = if sid.is_empty() { "unbekannt" } else { sid };
        anyhow::anyhow!(
            "{} gehört nicht SYSTEM oder den Administratoren (Besitzer: {who}). Der Eintrag könnte \
             von einem Benutzer vorab angelegt worden sein und wird deshalb nicht benutzt. Bitte \
             von einem Administrator prüfen und löschen lassen; das Programm legt fehlende Ordner \
             beim nächsten Start mit passenden Rechten neu an.",
            path.display()
        )
    }

    fn reparse_point(path: &Path) -> anyhow::Error {
        anyhow::anyhow!(
            "{} ist ein Verknüpfungspunkt (Junction oder symbolische Verknüpfung) und wird aus \
             Sicherheitsgründen nicht benutzt. Bitte den Eintrag von einem Administrator prüfen \
             und entfernen lassen; das Programm legt fehlende Ordner danach neu an.",
            path.display()
        )
    }

    pub fn secure_data_dir(
        dir: &Path,
        subdirs: &[(&str, bool)],
        log: &mut Vec<String>,
    ) -> Result<()> {
        if fs::symlink_metadata(dir).is_err() {
            // Gibt es ihn inzwischen doch (`false`), wird er wie ein vorhandener geprüft.
            create_locked_dir(dir)
                .with_context(|| format!("Kann den Datenordner {} nicht anlegen", dir.display()))?;
        }
        // Das Handle bleibt bis zum Ende offen: Der Datenordner lässt sich solange nicht tauschen.
        let h = open(dir)?;
        let o = inspect(&h, dir)?;
        if o.is_reparse() {
            return Err(reparse_point(dir));
        }
        if !o.is_dir() {
            bail!(
                "{} ist kein Ordner. Bitte die Datei von einem Administrator prüfen und entfernen \
                 lassen.",
                dir.display()
            );
        }
        if !trusted_owner(&o.owner) {
            return Err(untrusted_owner(dir, &o.owner));
        }
        let changed = !(o.protected && o.locked());
        if changed {
            apply(&h, dir, DATA_DIR_SDDL, true)?;
            log.push(format!(
                "Rechte des Datenordners {} waren zu weit und wurden zurückgesetzt (mit Inhalt)",
                dir.display()
            ));
        }
        for &(name, deep) in subdirs {
            let sub = dir.join(name);
            if fs::symlink_metadata(&sub).is_err() {
                create_locked_dir(&sub)?;
            }
            if !secure_entry(&sub, changed, deep, log)? {
                bail!(
                    "{} ist kein Ordner. Bitte die Datei von einem Administrator prüfen und \
                     entfernen lassen.",
                    sub.display()
                );
            }
        }
        drop(h);
        Ok(())
    }

    /// Prüft einen Eintrag unterhalb des Datenordners und setzt seine Rechte zurück, wenn sie
    /// abweichen oder `force` gilt; mit `deep` bei Ordnern danach auch den Inhalt. Eine Datei mit
    /// mehreren Namen (harte Verknüpfung) teilt ihre Rechte mit einem Eintrag an anderer Stelle;
    /// sie wird dabei nicht verändert, sondern nur ihr Name hier entfernt. Liefert, ob der Eintrag
    /// ein Ordner ist (`false` auch für einen entfernten Namen).
    fn secure_entry(path: &Path, force: bool, deep: bool, log: &mut Vec<String>) -> Result<bool> {
        let h = open(path)?;
        let o = inspect(&h, path)?;
        if o.is_reparse() {
            return Err(reparse_point(path));
        }
        if !trusted_owner(&o.owner) {
            return Err(untrusted_owner(path, &o.owner));
        }
        let is_dir = o.is_dir();
        if o.locked() && !force {
            return Ok(is_dir);
        }
        if !is_dir && o.links > 1 {
            // Ohne Freigabe zum Löschen hält das Handle den Namen fest – zuerst schließen. Der
            // Ordner darüber ist schon zurückgesetzt; entfernt wird nur dieser Name.
            drop(h);
            fs::remove_file(path).with_context(|| {
                format!(
                    "{} ist eine harte Verknüpfung (mehrere Namen) und lässt sich nicht entfernen. \
                     Bitte die Datei von einem Administrator prüfen und löschen lassen.",
                    path.display()
                )
            })?;
            log.push(format!(
                "{} entfernt: harte Verknüpfung in einem Ordner mit zu weiten Rechten",
                path.display()
            ));
            return Ok(false);
        }
        apply(
            &h,
            path,
            if is_dir {
                DATA_DIR_SDDL
            } else {
                DATA_FILE_SDDL
            },
            false,
        )?;
        if !force {
            log.push(format!(
                "Rechte von {} waren zu weit und wurden zurückgesetzt{}",
                path.display(),
                if is_dir && deep { " (mit Inhalt)" } else { "" }
            ));
        }
        if is_dir && deep {
            // Das Handle des Ordners bleibt offen, während sein Inhalt geprüft wird.
            for e in fs::read_dir(path)
                .with_context(|| format!("Kann {} nicht lesen", path.display()))?
            {
                secure_entry(&e?.path(), true, true, log)?;
            }
        }
        Ok(is_dir)
    }
}

/// Titelleiste hell oder dunkel (Windows 10 20H1+ / 11, `DWMWA_USE_IMMERSIVE_DARK_MODE`).
/// Rückgabe: Aufruf erfolgreich.
#[cfg(windows)]
pub fn set_dark_title_bar(hwnd: isize, dark: bool) -> bool {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const i32, size: u32) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    let value = i32::from(dark);
    // SAFETY: gültiges Fenster-Handle von winit, Wert ist ein BOOL (4 Bytes)
    let hr = unsafe { DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &value, 4) };
    hr >= 0
}

/// Freier Platz auf dem Laufwerk, auf dem `dir` liegt (nur Windows; sonst `None`).
#[cfg(windows)]
pub fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    // Der Ordner selbst muss nicht existieren – der nächste vorhandene Elternordner zählt.
    let existing = dir.ancestors().find(|a| a.is_dir())?;
    let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    // SAFETY: nullterminierter Pfad; nicht benötigte Ausgaben dürfen null sein
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(avail)
}

#[cfg(not(windows))]
pub fn free_space(_dir: &Path) -> Option<u64> {
    None
}

/// Dateiattribute (`FILE_ATTRIBUTE_*`) für [`file_attributes`] / [`set_file_attributes`].
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_ARCHIVE: u32 = 0x20;
pub const ATTR_NORMAL: u32 = 0x80;

/// Dateiattribute einer Datei (nur Windows; sonst `None`).
#[cfg(windows)]
pub fn file_attributes(path: &Path) -> Option<u32> {
    use std::os::windows::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| m.file_attributes())
}

#[cfg(not(windows))]
pub fn file_attributes(_path: &Path) -> Option<u32> {
    None
}

/// Setzt die Dateiattribute (z. B. versteckt/System bei winre.wim). Unter anderen Systemen wird
/// nur der Schreibschutz entsprechend gesetzt.
#[cfg(windows)]
pub fn set_file_attributes(path: &Path, attrs: u32) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: nullterminierter Pfad
    if unsafe { SetFileAttributesW(wide.as_ptr(), attrs) } == 0 {
        bail!(
            "Kann die Attribute von {} nicht setzen: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_file_attributes(path: &Path, attrs: u32) -> Result<()> {
    let mut p = fs::metadata(path)?.permissions();
    // FILE_ATTRIBUTE_READONLY
    p.set_readonly(attrs & 0x1 != 0);
    fs::set_permissions(path, p)?;
    Ok(())
}

/// Entfernt den Schreibschutz einer vorhandenen Datei (fehlt sie, passiert nichts).
pub fn make_writable(path: &Path) -> Result<()> {
    let Ok(md) = fs::metadata(path) else {
        return Ok(());
    };
    if md.permissions().readonly() {
        let mut p = md.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        fs::set_permissions(path, p).with_context(|| {
            format!(
                "Kann den Schreibschutz von {} nicht entfernen",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Startet ein Programm ohne Konsolenfenster mit umgeleiteter Ausgabe; stderr wird in einem
/// eigenen Thread gesammelt (sonst kann ein volles stderr-Rohr den Prozess blockieren).
fn spawn_piped(program: &str, raw: &[String]) -> Result<(Child, JoinHandle<Vec<u8>>)> {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        for a in raw {
            cmd.raw_arg(a);
        }
    }
    #[cfg(not(windows))]
    cmd.args(raw);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("{program} konnte nicht gestartet werden"))?;
    let mut stderr = child.stderr.take().expect("stderr");
    let err_thread = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        s
    });
    Ok((child, err_thread))
}

/// Wartet auf das Prozessende, protokolliert stderr und liefert den Exit-Code.
fn finish(ctx: &JobCtx, child: &mut Child, err_thread: JoinHandle<Vec<u8>>) -> Result<i32> {
    let status = child.wait()?;
    let err = err_thread.join().unwrap_or_default();
    for l in String::from_utf8_lossy(&err)
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        ctx.log(format!("  ! {l}"));
    }
    ctx.progress(None);
    Ok(status.code().unwrap_or(-1))
}

/// Zerlegt einen Ausgabeblock an CR/LF in Zeilen (angefangene Zeilen bleiben in `pending`).
fn split_lines(
    ctx: &JobCtx,
    chunk: &[u8],
    pending: &mut Vec<u8>,
    lines: &mut Vec<String>,
    log: bool,
) {
    for &b in chunk {
        if b == b'\r' || b == b'\n' {
            flush_line(ctx, pending, lines, log);
        } else {
            pending.push(b);
        }
    }
}

fn flush_line(ctx: &JobCtx, pending: &mut Vec<u8>, lines: &mut Vec<String>, log: bool) {
    if pending.is_empty() {
        return;
    }
    let line = String::from_utf8_lossy(pending).trim_end().to_string();
    pending.clear();
    if line.trim().is_empty() {
        return;
    }
    // DISM-Fortschrittsbalken: "[====    42.0%    ]"
    if let Some(p) = parse_percent(&line) {
        ctx.progress(Some(p));
        return;
    }
    if log {
        ctx.log(format!("  {}", line.trim()));
    }
    lines.push(line);
}

fn parse_percent(line: &str) -> Option<f32> {
    let t = line.trim();
    if !t.starts_with('[') {
        return None;
    }
    let pct = t.find('%')?;
    let start = t[..pct].rfind(|c: char| !(c.is_ascii_digit() || c == '.'))? + 1;
    t[start..pct]
        .parse::<f32>()
        .ok()
        .map(|v| (v / 100.0).clamp(0.0, 1.0))
}

/// Führt ein PowerShell-Skript aus. Das Skript geht im Klartext als `-Command` an PowerShell
/// (nach den Windows-Regeln gequotet) und steht Zeile für Zeile lesbar im Protokoll.
pub fn powershell(ctx: &JobCtx, script: &str) -> Result<Output> {
    let args = powershell_args(ctx, script);
    exec(ctx, &powershell_exe(), &args, true)
}

/// Wie [`powershell`], aber bei „Abbrechen“ wird PowerShell beendet und die Ausgabe nicht
/// zeilenweise protokolliert. Nur für Abrufe und Prüfsummen – nie für ISO-Einbinden oder DISM.
pub fn powershell_killable(ctx: &JobCtx, script: &str) -> Result<Output> {
    let args = powershell_args(ctx, script);
    exec_killable(ctx, &powershell_exe(), &args)
}

fn powershell_args(ctx: &JobCtx, script: &str) -> [String; 6] {
    // Ohne die erste Zeile schreibt PowerShell Fortschrittsmeldungen als CLIXML nach stderr;
    // die zweite sorgt dafür, dass Umlaute in Meldungen als UTF-8 ankommen (sonst OEM-Codepage);
    // die dritte lässt jeden Fehler das Skript mit Exit-Code 1 beenden.
    let script = format!(
        "$ProgressPreference = 'SilentlyContinue'\n\
         [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n\
         $ErrorActionPreference = 'Stop'\n\
         {script}"
    );
    ctx.log(format!(
        "> {} -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command <Skript>:",
        powershell_exe()
    ));
    for l in script.lines().filter(|l| !l.trim().is_empty()) {
        ctx.log(format!("    | {l}"));
    }
    [
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-Command".to_string(),
        win_quote(&script),
    ]
}

/// Quotet ein Argument für die Windows-Befehlszeile (Regeln von CommandLineToArgvW / MSVC-CRT):
/// `"` wird zu `\"`, Backslashes direkt vor einem `"` und am Ende werden verdoppelt.
pub fn win_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

pub fn ps_quote(p: &Path) -> String {
    ps_literal(&p.display().to_string())
}

/// Text als PowerShell-String in einfachen Anführungszeichen. PowerShell wertet auch die
/// typografischen Apostrophe (U+2018–U+201B) als Begrenzer, daher werden alle verdoppelt.
pub fn ps_literal(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Bindet eine ISO **ohne Laufwerksbuchstaben** ein (kein Explorer-/Automatik-Popup) und liefert
/// den Volume-Pfad (`\\?\Volume{…}\`). War die ISO schon eingebunden, wird ihr Volume genutzt.
/// Der Rückgabewert `true` heißt: Das Tool hat sie eingebunden und muss sie wieder lösen.
pub fn mount_iso(ctx: &JobCtx, iso: &Path) -> Result<(PathBuf, bool)> {
    // Scheitert schon das Einbinden (z. B. ISO auf einer Ordnerfreigabe einer VM, die kein
    // echtes SMB ist: „Falscher Parameter“), fängt das Skript den Fehler ab und meldet ihn als
    // eine Zeile – der Ablauf kopiert die ISO dann und braucht keine rohe PowerShell-Meldung.
    let script = format!(
        "$p = {p}\n\
         try {{\n\
           $img = Get-DiskImage -ImagePath $p\n\
           if ($img.Attached) {{ Write-Output 'BEREITS=1' }} else {{ Mount-DiskImage -ImagePath $p -NoDriveLetter | Out-Null }}\n\
         }} catch {{\n\
           $h = if (\"$($_.FullyQualifiedErrorId)\" -match 'HRESULT (0x[0-9A-Fa-f]{{8}})') {{ $Matches[1] }} else {{ '0x{{0:X8}}' -f $_.Exception.HResult }}\n\
           Write-Output (\"FEHLER=\" + $_.Exception.Message.Trim().TrimEnd('.') + \" ($h)\")\n\
           exit 2\n\
         }}\n\
         $v = $null\n\
         for ($n = 0; $n -lt 40 -and -not $v; $n++) {{\n\
           $v = Get-DiskImage -ImagePath $p | Get-Volume | Select-Object -First 1 -ExpandProperty Path\n\
           if (-not $v) {{ Start-Sleep -Milliseconds 250 }}\n\
         }}\n\
         if (-not $v) {{ throw 'Kein Volume fuer die ISO gefunden' }}\n\
         Write-Output \"VOLUME=$v\"\n",
        p = ps_quote(iso)
    );
    // Ausgabe nicht zeilenweise protokollieren: die FEHLER-Zeile erscheint als Hinweis des
    // Ablaufs; alles andere wird unten wie gewohnt protokolliert. stderr bleibt sichtbar.
    let args = powershell_args(ctx, &script);
    let out = exec(ctx, &powershell_exe(), &args, false)?;
    let result = parse_mount_output(&out.lines, out.code);
    if result.is_ok() || !out.lines.iter().any(|l| l.trim().starts_with("FEHLER=")) {
        for l in &out.lines {
            ctx.log(format!("  {}", l.trim()));
        }
    }
    result
}

/// Wertet die Ausgabe des Einbinde-Skripts aus (siehe [`mount_iso`]).
fn parse_mount_output(lines: &[String], code: i32) -> Result<(PathBuf, bool)> {
    let value = |key: &str| {
        lines
            .iter()
            .find_map(|l| l.trim().strip_prefix(key).map(str::to_string))
    };
    if let Some(e) = value("FEHLER=") {
        bail!("Windows kann die ISO nicht einbinden: {e}");
    }
    match value("VOLUME=") {
        Some(v) if code == 0 && is_volume_path(&v) => {
            let already = lines.iter().any(|l| l.trim() == "BEREITS=1");
            Ok((PathBuf::from(v), !already))
        }
        _ => bail!("ISO konnte nicht eingebunden werden (Exit-Code {code})"),
    }
}

/// `\\?\Volume{GUID}\` – so meldet `Get-Volume` ein Volume ohne Laufwerksbuchstaben.
fn is_volume_path(v: &str) -> bool {
    v.strip_prefix(r"\\?\Volume{")
        .and_then(|r| r.strip_suffix(r"}\"))
        .is_some_and(|g| g.len() == 36 && g.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

pub fn dismount_iso(ctx: &JobCtx, iso: &Path) -> Result<()> {
    let script = format!(
        "Dismount-DiskImage -ImagePath {} | Out-Null\n",
        ps_quote(iso)
    );
    let out = powershell(ctx, &script)?;
    if out.code != 0 {
        bail!("ISO konnte nicht gelöst werden (Exit-Code {})", out.code);
    }
    Ok(())
}

/// Kopiert einen Verzeichnisbaum mit Fortschritt und entfernt den Schreibschutz der Kopien.
pub fn copy_tree(ctx: &JobCtx, src: &Path, dst: &Path) -> Result<()> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_files(src, Path::new(""), &mut files, &mut dirs)?;
    let total: u64 = files.iter().map(|(_, s)| *s).sum();
    ctx.log(format!("{} Dateien, {}", files.len(), human(total)));
    fs::create_dir_all(dst)?;
    for d in &dirs {
        fs::create_dir_all(dst.join(d))?;
    }
    let mut done = 0u64;
    let mut buf = vec![0u8; 8 << 20];
    for (rel, _) in &files {
        ctx.check_cancel()?;
        let to = dst.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        copy_with_progress(ctx, &src.join(rel), &to, &mut buf, &mut done, total)?;
    }
    ctx.progress(None);
    Ok(())
}

/// Kopiert eine einzelne (große) Datei mit Fortschritt; abbrechbar.
pub fn copy_file(ctx: &JobCtx, src: &Path, dst: &Path) -> Result<()> {
    let total = fs::metadata(src)
        .with_context(|| format!("Kann {} nicht lesen", src.display()))?
        .len();
    ctx.log(format!("Kopiere {} ({})", src.display(), human(total)));
    let mut buf = vec![0u8; 8 << 20];
    let mut done = 0u64;
    let r = copy_with_progress(ctx, src, dst, &mut buf, &mut done, total);
    ctx.progress(None);
    r
}

fn copy_with_progress(
    ctx: &JobCtx,
    from: &Path,
    to: &Path,
    buf: &mut [u8],
    done: &mut u64,
    total: u64,
) -> Result<()> {
    let mut r = File::open(from).with_context(|| format!("Kann {} nicht lesen", from.display()))?;
    let mut w = File::create(to).with_context(|| format!("Kann {} nicht anlegen", to.display()))?;
    loop {
        let n = r.read(buf)?;
        if n == 0 {
            return Ok(());
        }
        w.write_all(&buf[..n])?;
        // Auch mitten in großen Dateien (install.wim) abbrechbar; der halbe Arbeitsordner
        // wird beim nächsten Einlesen ohnehin neu angelegt.
        ctx.check_cancel()?;
        *done += n as u64;
        if total > 0 {
            ctx.progress(Some(*done as f32 / total as f32));
        }
    }
}

fn collect_files(
    root: &Path,
    rel: &Path,
    out: &mut Vec<(PathBuf, u64)>,
    dirs: &mut Vec<PathBuf>,
) -> Result<()> {
    let dir = root.join(rel);
    for e in fs::read_dir(&dir).with_context(|| format!("Kann {} nicht lesen", dir.display()))? {
        let e = e?;
        let md = e.metadata()?;
        let r = rel.join(e.file_name());
        if md.is_dir() {
            dirs.push(r.clone());
            collect_files(root, &r, out, dirs)?;
        } else {
            out.push((r, md.len()));
        }
    }
    Ok(())
}

/// Löscht einen Ordner samt Inhalt, auch wenn Dateien schreibgeschützt sind. Ist `dir` selbst ein
/// Verknüpfungspunkt (Junction, symbolische Verknüpfung), wird nur die Verknüpfung entfernt – ihr
/// Ziel bleibt unberührt.
pub fn remove_dir_force(dir: &Path) -> Result<()> {
    let md = match fs::symlink_metadata(dir) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("Kann {} nicht lesen", dir.display())),
    };
    if is_link(&md) {
        return fs::remove_dir(dir)
            .or_else(|_| fs::remove_file(dir))
            .with_context(|| format!("Kann die Verknüpfung {} nicht löschen", dir.display()));
    }
    clear_readonly(dir)?;
    fs::remove_dir_all(dir).with_context(|| format!("Kann {} nicht löschen", dir.display()))
}

/// Verknüpfungspunkt (aus `symlink_metadata`): symbolische Verknüpfung, unter Windows jeder
/// Reparse-Point (auch Junction).
fn is_link(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    md.file_type().is_symlink()
}

fn clear_readonly(dir: &Path) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let md = e.metadata()?;
        if md.is_dir() {
            clear_readonly(&e.path())?;
        } else if md.permissions().readonly() {
            let mut p = md.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            fs::set_permissions(e.path(), p)?;
        }
    }
    Ok(())
}

/// Ausweich-Arbeitsordner auf dem Systemlaufwerk, z. B. `C:\ISO-Arbeitsordner`.
pub fn default_work_dir() -> PathBuf {
    let drive = std::env::var("SystemDrive")
        .ok()
        .filter(|d| d.len() == 2 && d.ends_with(':'))
        .unwrap_or_else(|| "C:".to_string());
    PathBuf::from(format!("{drive}\\ISO-Arbeitsordner"))
}

/// Grund, warum `dir` als Arbeitsordner nicht taugt (`None` = in Ordnung).
///
/// DISM bindet install.wim per Dateisystemfilter in den Ordner `mount` ein. Das scheitert in Ordnern,
/// die ein Cloud-Dienst verwaltet (OneDrive: „Zugriff verweigert“, 0x80070005) und auf Netzfreigaben.
/// Zudem würde ein Cloud-Dienst die gut 20 GB Zwischendateien hochladen.
pub fn work_dir_problem(dir: &Path) -> Option<String> {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    if is_network_path(&dir) {
        return Some("liegt auf einer Netzwerkfreigabe".to_string());
    }
    for var in ["OneDriveCommercial", "OneDriveConsumer", "OneDrive"] {
        if let Some(root) = std::env::var_os(var).filter(|r| !r.is_empty())
            && is_within(&dir, Path::new(&root))
        {
            return Some(format!(
                "liegt im OneDrive-Ordner ({})",
                Path::new(&root).display()
            ));
        }
    }
    if in_cloud_folder(&dir) {
        return Some("liegt in einem Ordner, den ein Cloud-Dienst synchronisiert".to_string());
    }
    None
}

/// `\\server\freigabe\…` bzw. `\\?\UNC\…` – aber nicht `\\?\C:\…`.
fn is_network_path(p: &Path) -> bool {
    let s = p.to_string_lossy().replace('/', "\\");
    let upper = s.to_uppercase();
    if let Some(rest) = upper
        .strip_prefix(r"\\?\")
        .or_else(|| upper.strip_prefix(r"\\.\"))
    {
        return rest.starts_with(r"UNC\");
    }
    s.starts_with(r"\\")
}

/// `p` ist `root` selbst oder liegt darunter (Groß-/Kleinschreibung egal, wie unter Windows).
fn is_within(p: &Path, root: &Path) -> bool {
    let norm = |x: &Path| {
        let s = x.to_string_lossy().replace('/', "\\").to_lowercase();
        s.trim_end_matches('\\').to_string()
    };
    let (p, root) = (norm(p), norm(root));
    !root.is_empty() && (p == root || p.starts_with(&format!("{root}\\")))
}

/// Der Ordner oder ein vorhandener übergeordneter Ordner trägt Attribute des Windows-Cloud-Filters
/// (Platzhalter, „immer auf diesem Gerät behalten“ usw.) – so erkennt man auch andere Dienste als OneDrive.
#[cfg(windows)]
fn in_cloud_folder(dir: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const RECALL_ON_OPEN: u32 = 0x0004_0000;
    const PINNED: u32 = 0x0008_0000;
    const UNPINNED: u32 = 0x0010_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const CLOUD: u32 = RECALL_ON_OPEN | PINNED | UNPINNED | RECALL_ON_DATA_ACCESS;
    dir.ancestors()
        .filter_map(|a| fs::metadata(a).ok())
        .any(|md| md.file_attributes() & CLOUD != 0)
}

#[cfg(not(windows))]
fn in_cloud_folder(_dir: &Path) -> bool {
    false
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.2} {}", UNITS[u]).replace('.', ",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_paths() {
        assert!(is_network_path(Path::new(r"\\server\share\arbeit")));
        assert!(is_network_path(Path::new(r"\\?\UNC\server\share")));
        assert!(is_network_path(Path::new("//server/share")));
        assert!(!is_network_path(Path::new(r"\\?\C:\arbeit")));
        assert!(!is_network_path(Path::new(r"C:\arbeit")));
    }

    #[test]
    fn within_root() {
        let root = Path::new(r"C:\Users\x\OneDrive - Firma & Co. KG");
        assert!(is_within(
            Path::new(r"c:\users\x\onedrive - firma & co. kg\Desktop\a"),
            root
        ));
        assert!(is_within(
            Path::new(r"C:\Users\x\OneDrive - Firma & Co. KG"),
            root
        ));
        assert!(is_within(
            Path::new(r"C:\Users\x\OneDrive - Firma & Co. KG\"),
            root
        ));
        assert!(!is_within(
            Path::new(r"C:\Users\x\OneDrive - Firma & Co. KG2\a"),
            root
        ));
        assert!(!is_within(Path::new(r"C:\ISO-Arbeitsordner"), root));
        assert!(!is_within(Path::new(r"C:\a"), Path::new("")));
    }

    /// Zerlegt eine Befehlszeile nach den Regeln von CommandLineToArgvW (für Argumente ab dem zweiten).
    fn split_windows(line: &str) -> Vec<String> {
        let (mut args, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let n = i - start;
                if i < chars.len() && chars[i] == '"' {
                    cur.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        i += 1;
                    }
                } else {
                    cur.extend(std::iter::repeat_n('\\', n));
                }
                any = true;
                continue;
            }
            match c {
                '"' => {
                    quoted = !quoted;
                    any = true;
                }
                ' ' | '\t' if !quoted => {
                    if any {
                        args.push(std::mem::take(&mut cur));
                        any = false;
                    }
                }
                _ => {
                    cur.push(c);
                    any = true;
                }
            }
            i += 1;
        }
        if any {
            args.push(cur);
        }
        args
    }

    #[test]
    fn windows_quoting_round_trips() {
        let samples = [
            "",
            "einfach",
            "mit Leerzeichen",
            "a\"b",
            "C:\\Pfad mit\\",
            "C:\\Pfad\\\"x",
            "\\\\server\\share\\",
            "Write-Output \"LAUFWERK=$l\"\nthrow \"Prüfsumme falsch: $h\"",
            "@{ 'updateIDs' = '[{\"size\":0,\"uidInfo\":\"x\"}]' }",
            "O\u{2019}Brien\t'x''y'",
        ];
        for s in samples {
            let line = format!("-Command {}", win_quote(s));
            assert_eq!(
                split_windows(&line),
                vec!["-Command".to_string(), s.to_string()],
                "{s:?}"
            );
        }
    }

    #[test]
    fn percent_parsing() {
        assert_eq!(
            parse_percent("[==========                 18.0%                          ]"),
            Some(0.18)
        );
        assert_eq!(
            parse_percent("[==========================100.0%==========================]"),
            Some(1.0)
        );
        assert_eq!(parse_percent("Index : 1"), None);
    }

    #[test]
    fn data_dir_rights_unchanged() {
        // Bewusst wörtlich: Änderungen an den Rechten nur mit Prüfung (siehe secure_data_dir).
        assert_eq!(DATA_DIR_SDDL, "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert!(trusted_owner("S-1-5-18"));
        assert!(trusted_owner("S-1-5-32-544"));
        for other in [
            "",
            "S-1-5-32-545",
            "S-1-5-21-1-2-3-1001",
            "S-1-1-0",
            "s-1-5-18",
        ] {
            assert!(!trusted_owner(other), "{other}");
        }
        assert_eq!(DATA_FILE_SDDL, "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)");
    }

    #[test]
    fn locked_dacl() {
        const SY: &str = "S-1-5-18";
        const BA: &str = "S-1-5-32-544";
        let ace = |kind, flags, mask, sid: &str| Ace {
            kind,
            flags,
            mask,
            sid: sid.to_string(),
        };
        // wie DATA_DIR_SDDL, eigene oder geerbte Einträge (ID = 0x10)
        let own = [ace(0, 0x3, 0x1F01FF, SY), ace(0, 0x3, 0x1F01FF, BA)];
        let inherited = [ace(0, 0x13, 0x1F01FF, SY), ace(0, 0x13, 0x1F01FF, BA)];
        assert!(dacl_locked(&own, true) && dacl_locked(&inherited, true));
        // Dateien brauchen keine Vererbung
        let file = [ace(0, 0x10, 0x1F01FF, SY), ace(0, 0x10, 0x1F01FF, BA)];
        assert!(dacl_locked(&file, false) && !dacl_locked(&file, true));
        // Verweigern ist unkritisch
        let mut deny = own.to_vec();
        deny.push(ace(1, 0x3, 0x1F01FF, "S-1-1-0"));
        assert!(dacl_locked(&deny, true));
        // Benutzer, Ersteller-Besitzer (nur vererbt) oder ein fremder ACE-Typ: nicht eng genug
        for extra in [
            ace(0, 0x2, 0x116, "S-1-5-32-545"),
            ace(0, 0xB, 0x1000_0000, "S-1-3-0"),
            ace(5, 0x3, 0x1F01FF, ""),
            ace(u8::MAX, 0, 0, ""),
        ] {
            let mut aces = own.to_vec();
            aces.push(extra.clone());
            assert!(!dacl_locked(&aces, true), "{extra:?}");
        }
        // Es fehlt Vollzugriff für Administratoren bzw. er gilt nur vererbt
        assert!(!dacl_locked(&own[..1], true));
        assert!(!dacl_locked(
            &[own[0].clone(), ace(0, 0xB, 0x1F01FF, BA)],
            true
        ));
        assert!(!dacl_locked(
            &[own[0].clone(), ace(0, 0x3, 0x1200A9, BA)],
            true
        ));
        // GENERIC_ALL zählt als Vollzugriff
        assert!(dacl_locked(
            &[own[0].clone(), ace(0, 0x3, 0x1000_0000, BA)],
            true
        ));
        assert!(!dacl_locked(&[], true));
    }

    #[cfg(unix)]
    #[test]
    fn remove_dir_force_removes_only_the_link() {
        let root = std::env::temp_dir().join(format!("w11s-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let target = root.join("ziel");
        fs::create_dir_all(target.join("unter")).unwrap();
        fs::write(target.join("unter").join("datei"), b"bleibt").unwrap();
        let mut p = fs::metadata(target.join("unter").join("datei"))
            .unwrap()
            .permissions();
        p.set_readonly(true);
        fs::set_permissions(target.join("unter").join("datei"), p).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        remove_dir_force(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        let md = fs::metadata(target.join("unter").join("datei")).unwrap();
        assert!(
            md.permissions().readonly(),
            "Ziel der Verknüpfung verändert"
        );
        // fehlender Pfad: nichts zu tun
        remove_dir_force(&link).unwrap();
        // echter Ordner samt schreibgeschützter Datei
        remove_dir_force(&target).unwrap();
        assert!(!target.exists());
        assert!(create_locked_dir(&target).unwrap());
        assert!(!create_locked_dir(&target).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn volume_paths() {
        assert!(is_volume_path(
            r"\\?\Volume{86468bbd-f2e6-11f1-a441-b04f28af2dc9}\"
        ));
        assert!(!is_volume_path(r"E:\"));
        assert!(!is_volume_path(r"\\?\Volume{86468bbd}\"));
        assert!(!is_volume_path(
            r"\\?\Volume{86468bbd-f2e6-11f1-a441-b04f28af2dc9}"
        ));
    }

    #[test]
    fn mount_output() {
        let l = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let vol = r"\\?\Volume{86468bbd-f2e6-11f1-a441-b04f28af2dc9}\";
        let (v, ours) = parse_mount_output(&l(&[&format!("VOLUME={vol}")]), 0).unwrap();
        assert_eq!(v, PathBuf::from(vol));
        assert!(ours);
        let (_, ours) =
            parse_mount_output(&l(&["BEREITS=1", &format!("VOLUME={vol}")]), 0).unwrap();
        assert!(!ours);
        let e = parse_mount_output(&l(&["FEHLER=Falscher Parameter (0x80070057)"]), 2).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Windows kann die ISO nicht einbinden: Falscher Parameter (0x80070057)"
        );
        let e = parse_mount_output(&[], 1).unwrap_err();
        assert_eq!(
            e.to_string(),
            "ISO konnte nicht eingebunden werden (Exit-Code 1)"
        );
        assert!(parse_mount_output(&l(&[&format!("VOLUME={vol}")]), 1).is_err());
    }
}
