//! DISM API (dismapi.dll) im Hilfsprozess.
//!
//! Das Programm startet sich für jeden DISM-Schritt selbst mit `dism-api …` neu. Der Hilfsprozess
//! lädt die DLL (ADK, falls installiert, sonst System32), führt genau einen Befehl aus und meldet
//! über stdout zeilenweise zurück:
//!
//! ```text
//! P <Anteil 0..1>                     Fortschritt
//! L <Text>                            Protokollzeile
//! K <Paket>\t<Zustand>                Paket (Paketliste)
//! E <Index>\t<Name>\t<Architektur>\t<Build>\t<Revision>   Edition
//! R <HRESULT hex>\t<Fehlertext>       Ergebnis, immer die letzte Zeile
//! ```
//!
//! Eine Zeile auf stdin (oder dessen Ende) setzt das Abbruch-Ereignis der API. DISM beachtet es
//! beim Einbinden/Aushängen, beim Einspielen von Updates nur in manchen Phasen (Tests: .NET-Update
//! nach 14 s abgebrochen, LCU lief trotz Abbruch 22 min zu Ende) – der Hilfsprozess
//! wird trotzdem nie hart beendet, sonst bleiben DismHost-Prozesse und ein halb geändertes Image zurück.

use crate::dism::Package;

/// Unterbefehl, unter dem das Programm als Hilfsprozess läuft.
pub const HELPER_CMD: &str = "dism-api";

/// Allgemeiner Fehler (E_FAIL), wenn die API selbst nicht erreichbar ist.
pub const E_FAIL: i32 = 0x8000_4005_u32 as i32;

/// Eine Edition aus `DismGetImageInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRec {
    pub index: u32,
    pub name: String,
    /// `x64`, `arm64`, `x86` (wie dism.exe)
    pub arch: String,
    pub build: u32,
    pub revision: u32,
}

/// Eine Rückmeldung des Hilfsprozesses.
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Progress(f32),
    Log(String),
    Package(Package),
    Image(ImageRec),
    Result { hr: i32, msg: String },
}

/// Tabulatoren und Zeilenumbrüche würden das Zeilenprotokoll zerlegen.
fn clean(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ").trim().to_string()
}

impl Msg {
    pub fn encode(&self) -> String {
        match self {
            Msg::Progress(p) => format!("P {p:.4}"),
            Msg::Log(t) => format!("L {}", clean(t)),
            Msg::Package(p) => format!("K {}\t{}", clean(&p.identity), clean(&p.state)),
            Msg::Image(i) => format!(
                "E {}\t{}\t{}\t{}\t{}",
                i.index,
                clean(&i.name),
                clean(&i.arch),
                i.build,
                i.revision
            ),
            Msg::Result { hr, msg } => format!("R {:08X}\t{}", *hr as u32, clean(msg)),
        }
    }

    pub fn parse(line: &str) -> Option<Msg> {
        let (tag, rest) = line.split_once(' ').unwrap_or((line, ""));
        match tag {
            "P" => rest.trim().parse().ok().map(Msg::Progress),
            "L" => Some(Msg::Log(rest.to_string())),
            "K" => {
                let (identity, state) = rest.split_once('\t')?;
                Some(Msg::Package(Package {
                    identity: identity.to_string(),
                    state: state.to_string(),
                }))
            }
            "E" => {
                let f: Vec<&str> = rest.split('\t').collect();
                let [index, name, arch, build, revision] = f.as_slice() else {
                    return None;
                };
                Some(Msg::Image(ImageRec {
                    index: index.parse().ok()?,
                    name: name.to_string(),
                    arch: arch.to_string(),
                    build: build.parse().ok()?,
                    revision: revision.parse().ok()?,
                }))
            }
            "R" => {
                let (hr, msg) = rest.split_once('\t').unwrap_or((rest, ""));
                let hr = u32::from_str_radix(hr.trim(), 16).ok()? as i32;
                Some(Msg::Result {
                    hr,
                    msg: msg.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// Zustand eines Pakets (`DismPackageFeatureState`) in der Schreibweise von dism.exe.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn state_name(state: i32) -> String {
    match state {
        0 => "Not Present".into(),
        1 => "Uninstall Pending".into(),
        2 => "Staged".into(),
        3 => "Removed".into(),
        4 => "Installed".into(),
        5 => "Install Pending".into(),
        6 => "Superseded".into(),
        7 => "Partially Installed".into(),
        n => format!("Zustand {n}"),
    }
}

/// Architektur (`PROCESSOR_ARCHITECTURE_*`) in der Schreibweise von dism.exe.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn arch_name(arch: u32) -> String {
    match arch {
        0 => "x86".into(),
        5 => "arm".into(),
        9 => "x64".into(),
        12 => "arm64".into(),
        n => format!("unbekannt ({n})"),
    }
}

/// Einstieg des Hilfsprozesses: `dism-api <Log> <Scratch-Ordner> <Befehl> [Argumente]`.
pub fn helper_main(args: &[String]) -> std::process::ExitCode {
    #[cfg(windows)]
    {
        win::main(args)
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        println!(
            "{}",
            Msg::Result {
                hr: E_FAIL,
                msg: "Die DISM API gibt es nur unter Windows".into()
            }
            .encode()
        );
        std::process::ExitCode::FAILURE
    }
}

#[cfg(windows)]
mod win {
    //! FFI zu dismapi.dll. Die DISM-Strukturen sind mit `#pragma pack(1)` deklariert (dismapi.h),
    //! daher werden sie nicht als Rust-Structs, sondern über feste Byte-Offsets gelesen.
    #![allow(clippy::missing_transmute_annotations)]

    use super::{E_FAIL, ImageRec, Msg, arch_name, state_name};
    use crate::dism::Package;
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicU32, Ordering};

    type Hresult = i32;
    type Handle = *mut c_void;
    type Progress = unsafe extern "system" fn(u32, u32, *mut c_void);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn CreateEventW(attr: *mut c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
        fn SetEvent(event: Handle) -> i32;
    }

    /// Abhängige DLLs (DismCore usw.) aus dem Ordner der geladenen dismapi.dll laden.
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;
    /// `DismLogErrorsWarningsInfo`
    const LOG_LEVEL: i32 = 2;
    /// `DISM_MOUNT_READWRITE`, `DISM_MOUNT_READONLY`, `DISM_COMMIT_IMAGE`, `DISM_DISCARD_IMAGE`
    const MOUNT_READWRITE: u32 = 0;
    const MOUNT_READONLY: u32 = 1;
    const COMMIT: u32 = 0;
    const DISCARD: u32 = 1;
    /// `DismImageIndex`
    const BY_INDEX: i32 = 0;
    /// `DismPackageNone` (Paket nicht über Name/Pfad eingeschränkt)
    const PACKAGE_NONE: i32 = 0;
    /// `_DismCleanImage`: Typ Komponentenspeicher, Flag ResetBase (Belegung wie ManagedDism)
    const CLEAN_COMPONENT: i32 = 4;
    const CLEAN_RESET_BASE: i32 = 1;
    /// Größen der pack(1)-Strukturen
    const IMAGE_INFO_SIZE: usize = 140;
    const PACKAGE_SIZE: usize = 32;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn wide_path(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// # Safety
    /// `p` ist null oder zeigt auf eine nullterminierte UTF-16-Zeichenkette.
    unsafe fn read_wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut n = 0;
        // SAFETY: laut Vertrag nullterminiert
        while unsafe { *p.add(n) } != 0 {
            n += 1;
        }
        // SAFETY: n Zeichen vor der Null sind lesbar
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
    }

    /// # Safety
    /// `base + off .. + size_of::<T>()` liegt in einer von DISM gelieferten Struktur.
    unsafe fn field<T: Copy>(base: *const u8, off: usize) -> T {
        // SAFETY: siehe Vertrag; pack(1) → unausgerichtet lesen
        unsafe { std::ptr::read_unaligned(base.add(off).cast::<T>()) }
    }

    struct Api {
        path: PathBuf,
        initialize: unsafe extern "system" fn(i32, *const u16, *const u16) -> Hresult,
        shutdown: unsafe extern "system" fn() -> Hresult,
        last_error: unsafe extern "system" fn(*mut *const u8) -> Hresult,
        delete: unsafe extern "system" fn(*const c_void) -> Hresult,
        image_info: unsafe extern "system" fn(*const u16, *mut *const u8, *mut u32) -> Hresult,
        mount: unsafe extern "system" fn(
            *const u16,
            *const u16,
            u32,
            *const u16,
            i32,
            u32,
            Handle,
            Option<Progress>,
            *mut c_void,
        ) -> Hresult,
        unmount: unsafe extern "system" fn(
            *const u16,
            u32,
            Handle,
            Option<Progress>,
            *mut c_void,
        ) -> Hresult,
        cleanup_mountpoints: unsafe extern "system" fn() -> Hresult,
        open_session:
            unsafe extern "system" fn(*const u16, *const u16, *const u16, *mut u32) -> Hresult,
        close_session: unsafe extern "system" fn(u32) -> Hresult,
        get_packages: unsafe extern "system" fn(u32, *mut *const u8, *mut u32) -> Hresult,
        add_package: unsafe extern "system" fn(
            u32,
            *const u16,
            i32,
            i32,
            Handle,
            Option<Progress>,
            *mut c_void,
        ) -> Hresult,
        enable_feature: unsafe extern "system" fn(
            u32,
            *const u16,
            *const u16,
            i32,
            i32,
            *const *const u16,
            u32,
            i32,
            Handle,
            Option<Progress>,
            *mut c_void,
        ) -> Hresult,
        /// undokumentiert (StartComponentCleanup), fehlt evtl. in älteren DLLs
        clean_image: Option<
            unsafe extern "system" fn(
                u32,
                i32,
                i32,
                Handle,
                Option<Progress>,
                *mut c_void,
            ) -> Hresult,
        >,
    }

    /// Mögliche Orte der dismapi.dll: zuerst das Windows ADK (von Microsoft für Tools empfohlen),
    /// dann System32.
    fn candidates() -> Vec<PathBuf> {
        let mut v = Vec::new();
        if let Some(pf) = std::env::var_os("ProgramFiles(x86)") {
            v.push(PathBuf::from(pf).join(
                r"Windows Kits\10\Assessment and Deployment Kit\Deployment Tools\amd64\DISM\dismapi.dll",
            ));
        }
        v.push(PathBuf::from(crate::system::system_exe("dismapi.dll")));
        v
    }

    impl Api {
        fn load() -> Result<Api, String> {
            let mut problems = Vec::new();
            for path in candidates().into_iter().filter(|p| p.is_file()) {
                // SAFETY: voller Pfad, nullterminiert
                let module = unsafe {
                    LoadLibraryExW(
                        wide_path(&path).as_ptr(),
                        std::ptr::null_mut(),
                        LOAD_WITH_ALTERED_SEARCH_PATH,
                    )
                };
                if module.is_null() {
                    problems.push(format!("{} nicht ladbar", path.display()));
                    continue;
                }
                match Self::resolve(module, path.clone()) {
                    Ok(api) => return Ok(api),
                    Err(e) => problems.push(format!("{}: {e}", path.display())),
                }
            }
            if problems.is_empty() {
                problems.push("dismapi.dll nicht gefunden".into());
            }
            Err(problems.join("; "))
        }

        fn resolve(module: *mut c_void, path: PathBuf) -> Result<Api, String> {
            let proc = |name: &str| {
                let n = format!("{name}\0");
                // SAFETY: gültiges Modul, nullterminierter Name
                unsafe { GetProcAddress(module, n.as_ptr()) }
            };
            let need = |name: &str| {
                let p = proc(name);
                if p.is_null() {
                    Err(format!("{name} fehlt"))
                } else {
                    Ok(p)
                }
            };
            let clean = proc("_DismCleanImage");
            // SAFETY: Signaturen nach dismapi.h (Windows 10 ADK); _DismCleanImage nach ManagedDism
            unsafe {
                Ok(Api {
                    path,
                    initialize: std::mem::transmute(need("DismInitialize")?),
                    shutdown: std::mem::transmute(need("DismShutdown")?),
                    last_error: std::mem::transmute(need("DismGetLastErrorMessage")?),
                    delete: std::mem::transmute(need("DismDelete")?),
                    image_info: std::mem::transmute(need("DismGetImageInfo")?),
                    mount: std::mem::transmute(need("DismMountImage")?),
                    unmount: std::mem::transmute(need("DismUnmountImage")?),
                    cleanup_mountpoints: std::mem::transmute(need("DismCleanupMountpoints")?),
                    open_session: std::mem::transmute(need("DismOpenSession")?),
                    close_session: std::mem::transmute(need("DismCloseSession")?),
                    get_packages: std::mem::transmute(need("DismGetPackages")?),
                    add_package: std::mem::transmute(need("DismAddPackage")?),
                    enable_feature: std::mem::transmute(need("DismEnableFeature")?),
                    clean_image: if clean.is_null() {
                        None
                    } else {
                        Some(std::mem::transmute(clean))
                    },
                })
            }
        }

        /// Fehlertext der letzten fehlgeschlagenen API-Funktion dieses Threads.
        fn last_error_text(&self) -> String {
            let mut s: *const u8 = std::ptr::null();
            // SAFETY: DismString = { PCWSTR Value } (pack 1); wird mit DismDelete freigegeben
            unsafe {
                if (self.last_error)(&mut s) < 0 || s.is_null() {
                    return String::new();
                }
                let text = read_wide(field::<*const u16>(s, 0));
                (self.delete)(s.cast());
                text
            }
        }
    }

    fn emit(m: Msg) {
        println!("{}", m.encode());
    }

    // Fortschritt nur bei Änderung um mindestens 0,5 % melden (DISM ruft sehr oft auf).
    static LAST: AtomicU32 = AtomicU32::new(u32::MAX);

    unsafe extern "system" fn progress(current: u32, total: u32, _ud: *mut c_void) {
        if total == 0 {
            return;
        }
        let permille = (u64::from(current.min(total)) * 1000 / u64::from(total)) as u32;
        let last = LAST.load(Ordering::Relaxed);
        if last == u32::MAX || permille >= last + 5 || permille < last {
            LAST.store(permille, Ordering::Relaxed);
            emit(Msg::Progress(permille as f32 / 1000.0));
        }
    }

    /// Abbruch-Ereignis; wird gesetzt, sobald auf stdin eine Zeile ankommt oder stdin endet.
    fn cancel_event() -> Handle {
        // SAFETY: unbenanntes Ereignis mit manuellem Zurücksetzen
        let ev = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if !ev.is_null() {
            let addr = ev as usize;
            std::thread::spawn(move || {
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                // SAFETY: das Ereignis wird nie geschlossen (lebt bis Prozessende)
                unsafe { SetEvent(addr as Handle) };
            });
        }
        ev
    }

    /// Fehler: HRESULT und Text von `DismGetLastErrorMessage`, sofort nach dem fehlgeschlagenen
    /// Aufruf geholt (vor `DismCloseSession`, das den Text sonst überschreiben könnte).
    type Fail = (Hresult, String);

    fn plain(hr: Hresult) -> Fail {
        (hr, String::new())
    }

    struct Session<'a> {
        api: &'a Api,
        id: u32,
    }

    impl<'a> Session<'a> {
        fn open(api: &'a Api, dir: &Path) -> Result<Session<'a>, Fail> {
            let mut id = 0u32;
            // SAFETY: nullterminierter Pfad, Ausgabe-Zeiger gültig
            let hr = unsafe {
                (api.open_session)(
                    wide_path(dir).as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    &mut id,
                )
            };
            if hr < 0 {
                Err((hr, api.last_error_text()))
            } else {
                Ok(Session { api, id })
            }
        }
    }

    impl Drop for Session<'_> {
        fn drop(&mut self) {
            // SAFETY: gültige Sitzung
            unsafe { (self.api.close_session)(self.id) };
        }
    }

    fn arg(args: &[String], i: usize) -> Result<&str, Fail> {
        args.get(i)
            .map(String::as_str)
            .ok_or_else(|| (E_FAIL, format!("Argument {} fehlt", i + 1)))
    }

    /// Führt einen Befehl aus.
    fn run(api: &Api, cmd: &str, a: &[String], cancel: Handle) -> Result<Hresult, Fail> {
        let none = std::ptr::null_mut();
        LAST.store(u32::MAX, Ordering::Relaxed);
        let ok = |hr: Hresult| {
            if hr < 0 {
                Err((hr, api.last_error_text()))
            } else {
                Ok(hr)
            }
        };
        match cmd {
            "image-info" => {
                let (mut p, mut n) = (std::ptr::null::<u8>(), 0u32);
                let file = wide_path(Path::new(arg(a, 0)?));
                // SAFETY: Ausgabe ist ein Array von n DismImageInfo (pack 1), freigeben mit DismDelete
                let hr = unsafe { (api.image_info)(file.as_ptr(), &mut p, &mut n) };
                if hr < 0 {
                    return Err((hr, api.last_error_text()));
                }
                for i in 0..n as usize {
                    // SAFETY: i < n, Offsets nach dismapi.h mit pack(1)
                    let rec = unsafe {
                        let e = p.add(i * IMAGE_INFO_SIZE);
                        ImageRec {
                            index: field(e, 4),
                            name: read_wide(field(e, 8)),
                            arch: arch_name(field(e, 32)),
                            build: field(e, 92),
                            revision: field(e, 96),
                        }
                    };
                    emit(Msg::Image(rec));
                }
                // SAFETY: von DismGetImageInfo geliefert
                unsafe { (api.delete)(p.cast()) };
                Ok(hr)
            }
            "mount" => {
                let (wim, index, dir) = (arg(a, 0)?, arg(a, 1)?, arg(a, 2)?);
                let index: u32 = index.parse().map_err(|_| plain(E_FAIL))?;
                // optional viertes Argument „ro“: schreibgeschützt einbinden (nur lesen)
                let flags = match a.get(3).map(String::as_str) {
                    None => MOUNT_READWRITE,
                    Some("ro") => MOUNT_READONLY,
                    Some(_) => return Err(plain(E_FAIL)),
                };
                // SAFETY: nullterminierte Pfade, Ereignis/Callback gültig
                ok(unsafe {
                    (api.mount)(
                        wide_path(Path::new(wim)).as_ptr(),
                        wide_path(Path::new(dir)).as_ptr(),
                        index,
                        std::ptr::null(),
                        BY_INDEX,
                        flags,
                        cancel,
                        Some(progress),
                        none,
                    )
                })
            }
            "unmount" => {
                let flag = match arg(a, 1)? {
                    "commit" => COMMIT,
                    "discard" => DISCARD,
                    _ => return Err(plain(E_FAIL)),
                };
                // SAFETY: wie oben
                ok(unsafe {
                    (api.unmount)(
                        wide_path(Path::new(arg(a, 0)?)).as_ptr(),
                        flag,
                        cancel,
                        Some(progress),
                        none,
                    )
                })
            }
            "cleanup-mountpoints" => {
                // SAFETY: ohne Argumente
                ok(unsafe { (api.cleanup_mountpoints)() })
            }
            "packages" => {
                let s = Session::open(api, Path::new(arg(a, 0)?))?;
                let (mut p, mut n) = (std::ptr::null::<u8>(), 0u32);
                // SAFETY: Array von n DismPackage (pack 1, 32 Bytes), freigeben mit DismDelete
                let hr = unsafe { (api.get_packages)(s.id, &mut p, &mut n) };
                if hr < 0 {
                    return Err((hr, api.last_error_text()));
                }
                for i in 0..n as usize {
                    // SAFETY: i < n; PackageName @0, PackageState @8
                    let (identity, state) = unsafe {
                        let e = p.add(i * PACKAGE_SIZE);
                        (read_wide(field(e, 0)), field::<i32>(e, 8))
                    };
                    emit(Msg::Package(Package {
                        identity,
                        state: state_name(state),
                    }));
                }
                // SAFETY: von DismGetPackages geliefert
                unsafe { (api.delete)(p.cast()) };
                Ok(hr)
            }
            "add" => {
                let s = Session::open(api, Path::new(arg(a, 0)?))?;
                // IgnoreCheck = FALSE, PreventPending = FALSE (wie dism.exe /Add-Package)
                // SAFETY: wie oben
                ok(unsafe {
                    (api.add_package)(
                        s.id,
                        wide_path(Path::new(arg(a, 1)?)).as_ptr(),
                        0,
                        0,
                        cancel,
                        Some(progress),
                        none,
                    )
                })
            }
            "netfx3" => {
                let s = Session::open(api, Path::new(arg(a, 0)?))?;
                let source = wide_path(Path::new(arg(a, 1)?));
                let sources = [source.as_ptr()];
                // LimitAccess = TRUE, EnableAll = TRUE (wie /All /LimitAccess /Source:)
                // SAFETY: Quellpfad-Array mit einem Eintrag
                ok(unsafe {
                    (api.enable_feature)(
                        s.id,
                        wide("NetFx3").as_ptr(),
                        std::ptr::null(),
                        PACKAGE_NONE,
                        1,
                        sources.as_ptr(),
                        1,
                        1,
                        cancel,
                        Some(progress),
                        none,
                    )
                })
            }
            "clean" => {
                let Some(clean) = api.clean_image else {
                    emit(Msg::Log(format!(
                        "_DismCleanImage fehlt in {}",
                        api.path.display()
                    )));
                    return Err(plain(E_FAIL));
                };
                let s = Session::open(api, Path::new(arg(a, 0)?))?;
                // SAFETY: Signatur nach ManagedDism
                ok(unsafe {
                    clean(
                        s.id,
                        CLEAN_COMPONENT,
                        CLEAN_RESET_BASE,
                        cancel,
                        Some(progress),
                        none,
                    )
                })
            }
            other => {
                emit(Msg::Log(format!("Unbekannter Befehl: {other}")));
                Err(plain(E_FAIL))
            }
        }
    }

    pub fn main(args: &[String]) -> ExitCode {
        let finish = |hr: Hresult, msg: String| {
            emit(Msg::Result { hr, msg });
            if hr < 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        };
        let [log, scratch, cmd, rest @ ..] = args else {
            return finish(E_FAIL, "Aufruf: dism-api <Log> <Scratch> <Befehl> …".into());
        };
        let api = match Api::load() {
            Ok(api) => api,
            Err(e) => return finish(E_FAIL, format!("DISM API nicht verfügbar: {e}")),
        };
        if cmd == "image-info" {
            emit(Msg::Log(format!("DISM API: {}", api.path.display())));
        }
        let (log, scratch) = (wide_path(Path::new(log)), wide_path(Path::new(scratch)));
        // SAFETY: nullterminierte Pfade
        let hr = unsafe { (api.initialize)(LOG_LEVEL, log.as_ptr(), scratch.as_ptr()) };
        if hr < 0 {
            let text = api.last_error_text();
            return finish(hr, format!("DismInitialize: {text}"));
        }
        let cancel = cancel_event();
        let result = run(&api, cmd, rest, cancel);
        let (hr, text) = match result {
            Ok(hr) => (hr, String::new()),
            Err(fail) => fail,
        };
        // SAFETY: nach DismInitialize, alle Sitzungen sind geschlossen
        unsafe { (api.shutdown)() };
        finish(hr, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_round_trip() {
        let msgs = vec![
            Msg::Progress(0.425),
            Msg::Log("Hallo Welt".into()),
            Msg::Package(Package {
                identity: "Package_for_RollupFix~31bf3856ad364e35~amd64~~26100.9974.1.23".into(),
                state: "Installed".into(),
            }),
            Msg::Image(ImageRec {
                index: 6,
                name: "Windows 11 Pro".into(),
                arch: "x64".into(),
                build: 26300,
                revision: 9457,
            }),
            Msg::Result {
                hr: 0x800f_081e_u32 as i32,
                msg: "nicht zutreffend".into(),
            },
            Msg::Result {
                hr: 1,
                msg: String::new(),
            },
        ];
        for m in msgs {
            assert_eq!(Msg::parse(&m.encode()), Some(m));
        }
    }

    #[test]
    fn protocol_cleans_and_rejects() {
        let m = Msg::Log("a\tb\r\nc".into()).encode();
        assert_eq!(m, "L a b  c");
        assert_eq!(Msg::parse("X irgendwas"), None);
        assert_eq!(Msg::parse("E 1\tzu wenig"), None);
        assert_eq!(Msg::parse("R zz"), None);
        assert_eq!(Msg::parse("K ohne Tab"), None);
    }

    #[test]
    fn names() {
        assert_eq!(state_name(6), "Superseded");
        assert_eq!(state_name(2), "Staged");
        assert_eq!(arch_name(9), "x64");
        assert_eq!(arch_name(12), "arm64");
    }
}
