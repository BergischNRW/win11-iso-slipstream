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

/// Bindet eine ISO ein und liefert das Wurzelverzeichnis (z. B. `E:\`).
/// Der Rückgabewert `true` heißt: Das Tool hat sie eingebunden und muss sie wieder lösen.
pub fn mount_iso(ctx: &JobCtx, iso: &Path) -> Result<(PathBuf, bool)> {
    let script = format!(
        "$p = {p}\n\
         $img = Get-DiskImage -ImagePath $p\n\
         if ($img.Attached) {{ Write-Output 'BEREITS=1' }} else {{ Mount-DiskImage -ImagePath $p | Out-Null }}\n\
         $l = $null\n\
         for ($n = 0; $n -lt 40 -and -not $l; $n++) {{\n\
           $l = (Get-DiskImage -ImagePath $p | Get-Volume).DriveLetter\n\
           if (-not $l) {{ Start-Sleep -Milliseconds 250 }}\n\
         }}\n\
         if (-not $l) {{ throw 'Kein Laufwerksbuchstabe fuer die ISO gefunden' }}\n\
         Write-Output \"LAUFWERK=$l\"\n",
        p = ps_quote(iso)
    );
    let out = powershell(ctx, &script)?;
    let letter = out.lines.iter().find_map(|l| {
        l.trim()
            .strip_prefix("LAUFWERK=")
            .map(|s| s.trim().to_string())
    });
    match letter {
        Some(l) if out.code == 0 && l.len() == 1 => {
            let already = out.lines.iter().any(|l| l.trim() == "BEREITS=1");
            Ok((PathBuf::from(format!("{l}:\\")), !already))
        }
        _ => bail!(
            "ISO konnte nicht eingebunden werden (Exit-Code {})",
            out.code
        ),
    }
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
}
