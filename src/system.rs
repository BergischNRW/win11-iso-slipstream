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
    let root = std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .map_or_else(
            || std::path::PathBuf::from(r"C:\Windows"),
            std::path::PathBuf::from,
        );
    root.join("System32").join(rel).display().to_string()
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
    let script = format!(
        "$p = {p}\n\
         $img = Get-DiskImage -ImagePath $p\n\
         if ($img.Attached) {{ Write-Output 'BEREITS=1' }} else {{ Mount-DiskImage -ImagePath $p -NoDriveLetter | Out-Null }}\n\
         $v = $null\n\
         for ($n = 0; $n -lt 40 -and -not $v; $n++) {{\n\
           $v = Get-DiskImage -ImagePath $p | Get-Volume | Select-Object -First 1 -ExpandProperty Path\n\
           if (-not $v) {{ Start-Sleep -Milliseconds 250 }}\n\
         }}\n\
         if (-not $v) {{ throw 'Kein Volume fuer die ISO gefunden' }}\n\
         Write-Output \"VOLUME=$v\"\n",
        p = ps_quote(iso)
    );
    let out = powershell(ctx, &script)?;
    let volume = out
        .lines
        .iter()
        .find_map(|l| l.trim().strip_prefix("VOLUME=").map(str::to_string));
    match volume {
        Some(v) if out.code == 0 && is_volume_path(&v) => {
            let already = out.lines.iter().any(|l| l.trim() == "BEREITS=1");
            Ok((PathBuf::from(v), !already))
        }
        _ => bail!(
            "ISO konnte nicht eingebunden werden (Exit-Code {})",
            out.code
        ),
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

/// Löscht einen Ordner samt Inhalt, auch wenn Dateien schreibgeschützt sind.
pub fn remove_dir_force(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    clear_readonly(dir)?;
    fs::remove_dir_all(dir).with_context(|| format!("Kann {} nicht löschen", dir.display()))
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
}
