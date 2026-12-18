# AGENTS.md – Hinweise für KI-Assistenten und Mitwirkende

Diese Datei fasst die wichtigsten Regeln, Entscheidungen und Fallstricke des Projekts zusammen. Sie ist öffentlich;
die Bedienung für Anwender steht in der [README](README.md).

## Zweck

Win11 ISO Slipstream ist ein Windows-Werkzeug in Rust mit egui/eframe-Oberfläche. Es integriert Updates (.msu/.cab)
in Windows-11-ISOs und aktiviert .NET 3.5 aus `sources\sxs`. Außerdem entfernt es nicht benötigte Editionen, wandelt
install.esd in install.wim um und räumt das Image auf. Am Ende schreibt es mit einem eigenen ISO-Writer eine
bootfähige ISO. Die Befehlsfolge entspricht
[woshub.com – Add Updates into Windows Image](https://woshub.com/add-updates-into-windows-image/).

## Festgelegte Entscheidungen

Diese Punkte nicht ohne ausdrücklichen Auftrag ändern:

- **Zielplattform nur Windows 10/11**, nur **Windows-11-ISOs**. Entwickelt wird auch auf macOS/Linux per Cross-Compile.
- **Nur x64-Build** (`x86_64-pc-windows-gnu`). Auf Windows on ARM läuft die exe über die x64-Emulation; einen eigenen
  ARM64-Build gibt es nicht.
- Updates werden standardmäßig **nur in install.wim** eingespielt. WinRE, boot.wim und Setup Dynamic Update nur mit
  dem Schalter **„Setup und Wiederherstellung aktualisieren“** (`media_update`, standardmäßig **aus**).
- **ResetBase** bleibt im install.wim (Microsoft nennt dort nur StartComponentCleanup ohne ResetBase).
- **„UEFI-Start mit 2023-Zertifikat“** (`boot_2023`) ist standardmäßig **an**: UEFI-Bootdateien des Mediums kommen
  aus der ersten Edition (`Windows\Boot\EFI_EX`, `Windows\Boot\DVD_EX\EFI\en-US`). Fehlt eine Datei, ist das ein
  Fehler – kein stilles Zurückfallen auf die 2011-Dateien.
- **Eigener ISO-Writer** (`src/iso.rs`) statt oscdimg/Windows ADK.
- **Renderer wgpu** (DirectX 12), nicht glow/OpenGL. glow wäre rund 5 MB kleiner. Auf Rechnern ohne 3D-Treiber (RDP
  ohne GPU, VMs ohne 3D-Beschleunigung, Server) gibt es aber oft nur OpenGL 1.1, und das Fenster würde nicht starten.
- **Minimale Abhängigkeiten**: anyhow, eframe, rfd, unter Windows raw-window-handle (steckt ohnehin über eframe im
  Build; für die dunkle Titelleiste). Build: embed-manifest, embed-resource. Neue Crates nur mit gutem Grund.
- Die Oberfläche folgt der **Windows-Einstellung hell/dunkel** (`ThemePreference::System`), ohne eigenen Schalter.
- **Programm-Update** (`src/update.rs`): Beim Start Abfrage von `releases/latest` (keine Vorabversionen), Angebot im
  Hinweisbalken, Prüfung per `.sha256` aus demselben Release, abschaltbar mit `--no-update-check` und per Richtlinie
  `HKLM\SOFTWARE\Policies\BergischNRW\win11-iso-slipstream`, DWORD `DisableSelfUpdate = 1` (dann keine
  GitHub-Abfrage). Einzelne exe: Selbsttausch über `<exe>.old`. Installiert: MSI nach `…\programm`, unsichtbarer
  PowerShell-Hilfsprozess wartet auf das Programmende, `msiexec /i … /passive /norestart /l*v …`, bei 0/3010
  Neustart aus `InstallDir`. Nur ohne laufenden Vorgang. Bewusste Entscheidung: kein Signaturschutz gegen
  manipulierte Releases (bekanntes Restrisiko).
- **Zwei Auslieferungsformen, dauerhaft**: MSI (WiX **5.0.2** auf einem Windows-Runner, nicht neuer) und einzelne
  exe. Betriebsart „installiert“ = Ordner der laufenden exe gleich `InstallDir` aus
  `HKLM\SOFTWARE\BergischNRW\win11-iso-slipstream` (`src/paths.rs`). Installiert liegt alles zentral unter
  `C:\ProgramData\win11-iso-slipstream` (`tools`, `updates`, `programm`, `arbeit`); ein anderer Arbeitsordner
  verlegt nur `arbeit`. Einzelne exe: alles im Arbeitsordner (`tools`, `downloads`), nichts unter `%LOCALAPPDATA%`.
- **Update-Speicher**: Dateien, die 90 Tage nicht genutzt wurden (Index `.zuletzt-genutzt`, sonst Änderungsdatum),
  werden gelöscht – nie während eines Vorgangs. Knopf „Leeren“ in „Arbeitsordner und Ziel“. Gelöscht werden nur
  Update-Dateien mit Katalog-Namen, ihre `.aria2`-Reste, der Index und `.katalog` (`src/store.rs`).
- **Deinstallation** entfernt `C:\ProgramData\win11-iso-slipstream` komplett (`util:RemoveFolderEx`), ein Major
  Upgrade nicht (Property nur ohne `UPGRADINGPRODUCTCODE` gesetzt). Bedingung zusätzlich: Registry-Wert
  `DataDirVerified = "1"` unter `HKLM\SOFTWARE\BergischNRW\win11-iso-slipstream`; ihn setzt das Programm nach
  erfolgreicher Prüfung des Datenordners und löscht ihn, wenn die Prüfung scheitert (`paths::startup`). So löscht
  die Deinstallation keinen Ordner, den ein Benutzer vorab angelegt hat. Der `UpgradeCode` in
  `installer/win11-iso-slipstream.wxs` wird nie geändert.

## Aufbau

| Datei | Inhalt |
|---|---|
| `src/main.rs` | Start der GUI (optional `--no-update-check`) bzw. CLI (`build-iso`, `run`, `search`) |
| `src/gui.rs` | Oberfläche im Stil der Windows-11-Einstellungen: Schriften und Symbole, Palette mit System-Akzentfarbe, Karten, Schalter, Statusleiste mit Hauptknopf, einklappbares Protokoll |
| `src/job.rs` | Abläufe Einlesen/Suchen/Herunterladen/Aktualisieren im Hintergrund-Thread, Events per mpsc |
| `src/dism.rs` | DISM-Schritte: API-Aufrufe über den Hilfsprozess, Export per dism.exe (`/English`, `/Key:"Pfad"`) |
| `src/dismapi.rs` | DISM API (dismapi.dll) im Hilfsprozess `dism-api`: FFI, DLL-Auswahl (ADK, sonst System32), Zeilenprotokoll |
| `src/system.rs` | Prozess-Runner, PowerShell, Quoting, ISO einbinden, Kopieren |
| `src/catalog.rs` | Suche im Microsoft Update Catalog (wertet die HTML-Seiten aus, keine offizielle API) |
| `src/download.rs` | Download per aria2 (Fallback curl), Prüfsummen, erlaubte Hosts |
| `src/update.rs` | Programm-Update über GitHub-Releases (Prüfen, Laden, SHA-256, Selbsttausch bzw. MSI über msiexec, Neustart) |
| `src/paths.rs` | Betriebsart (installiert/einzelne exe), Ordnerwahl, Richtlinie, Startvorbereitung |
| `src/store.rs` | Update-Speicher: Index der letzten Nutzung, 90-Tage-Aufräumen, Größe, Leeren |
| `installer/win11-iso-slipstream.wxs` | MSI-Paket (WiX 5, Schema v4): Programmordner, Startmenü, Registry, Deinstallation |
| `src/iso.rs` | ISO-Writer: ISO 9660 + UDF 1.02 + El Torito (BIOS und UEFI) |
| `src/secureboot.rs` | Zertifizierungsstelle einer UEFI-Bootdatei aus dem Authenticode-Block (PE32/PE32+, eingebettet in efisys.bin) |
| `build.rs` | Admin-Manifest und Programm-Icon (`assets/`) |

## Bauen und prüfen

```
cargo fmt --check
cargo test
cargo clippy --target x86_64-pc-windows-gnu --all-targets -- -D warnings
cargo build --release --target x86_64-pc-windows-gnu
```

Für das Windows-Ziel wird MinGW-w64 gebraucht. Die CI (`.github/workflows/build.yml`) führt dieselben Schritte mit
fester Rust-Version (`RUST_VERSION`) aus. Clippy-Warnungen gelten als Fehler. Die GUI läuft nur unter Windows; auf
anderen Systemen sind nur Kompilieren, Tests und der CLI-Befehl `build-iso` sinnvoll.

## Konventionen

- **Sprache Deutsch** für Oberfläche, Protokoll, Fehlermeldungen, Kommentare und Commit-Nachrichten.
- **KI-Mitwirkung** nur im Commit-Trailer (`Co-Authored-By: …`) und in der README kennzeichnen, nicht in der Oberfläche.
- **Commit, Push, Tag und Release nur auf ausdrückliche Anweisung** des Maintainers.
- Arbeitsordner werden nur geleert, wenn sie die Markierungsdatei `.win11-iso-slipstream` enthalten. Diesen Schutz
  nie abschwächen.
- Nur gemessene oder gemeldete Werte anzeigen bzw. dokumentieren, nichts schätzen. Ungeprüftes als offen kennzeichnen.

## Sicherheitsregeln (nicht aufweichen)

- **Prozessargumente:** Pfade und Werte immer über `system::win_quote` (Regeln von CommandLineToArgvW) und `raw_arg`.
  Kein String-Zusammenbau mit eigenen Anführungszeichen.
- **PowerShell:** Skripte im Klartext über `-Command`, damit sie im Protokoll lesbar sind (kein `-EncodedCommand`).
  Zeichenketten nur über `ps_literal`/`ps_quote`; diese verdoppeln `'` und die typografischen Apostrophe
  U+2018–U+201B. Den gemeinsamen Vorspann (`$ErrorActionPreference='Stop'`, UTF-8-Ausgabe,
  `$ProgressPreference`) setzt `system.rs`, nicht jedes Skript selbst.
- **Downloads:**
  - nur https;
  - nur Hosts aus `ALLOWED_HOSTS` (Microsoft/Windows Update);
  - Dateinamen nur `[A-Za-z0-9._-]` mit .msu/.cab;
  - SHA-1 aus dem Katalog ist Pflicht;
  - aria2 wird als ZIP und als aria2c.exe per SHA-256 geprüft; gestartet wird nur eine geprüfte Kopie in einem
    eigenen Ordner unter `%SystemRoot%\Temp` (`download::Aria2`, `system::private_temp_dir`).
- **Abbrechen:**
  - DISM und das Einbinden der ISO laufen mit `run`/`exec` bzw. `run_helper` und werden nie hart beendet, weil sonst
    Mounts hängen bleiben. Der DISM-Hilfsprozess bekommt bei Abbruch eine Zeile auf stdin und setzt das
    Abbruch-Ereignis der API. Einbinden bricht ab; `DismAddPackage` nur in manchen Phasen (getestet: .NET-Update
    nach 14 s abgebrochen, LCU lief 22 min zu Ende). Verwerfen/Speichern/Aufräumen laufen mit `cancellable = false`,
    weil das Abbruch-Flag gesetzt bleibt und sie sonst sofort mit abbrechen würden.
  - Downloads, Katalogabruf und Prüfsummen laufen mit `run_killable`/`powershell_killable` und sind abbrechbar.
- Prozesse starten mit `CREATE_NO_WINDOW`; die exe fordert per Manifest Administratorrechte an.
- **Datenordner unter `%ProgramData%`** (nur installiert, `system::secure_data_dir`, früh beim Start von GUI und
  CLI): fehlt er, mit `CreateDirectoryW` direkt mit der SDDL `O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` anlegen (keine
  Lücke). Gibt es ihn, darf er kein Reparse-Point sein und muss SYSTEM oder Administratoren gehören, sonst Abbruch
  mit Meldung. Dasselbe für `tools`, `updates`, `programm`, `arbeit` (fehlende ebenfalls per `CreateDirectoryW`
  mit SDDL). Prüfen und Setzen nur über ein Handle (`CreateFileW` mit `FILE_FLAG_OPEN_REPARSE_POINT`, ohne
  `FILE_SHARE_DELETE`, `GetSecurityInfo`/`SetSecurityInfo`), nie über den Pfad (TOCTOU). Besitzer und DACL nur bei
  einer Abweichung setzen (`system::dacl_locked`), dann alle Unterordner zurücksetzen – `tools`, `updates`,
  `programm` samt Inhalt, `arbeit` nur selbst (eingebundenes Abbild); harte Verknüpfungen dabei nur entfernen.
  `install_msi` prüft `programm` vor dem Download erneut. Pfad über `FOLDERID_ProgramData`, nicht über die
  Umgebungsvariable. SDDL-Konstanten nur mit Prüfung ändern (Test).
- `system::remove_dir_force` entfernt bei einem Verknüpfungspunkt nur die Verknüpfung und folgt ihr nie.
- Update-Speicher: Dateien eines Auftrags vor `store::expire` mit `store::touch_all` als genutzt vermerken (CLI:
  vor `paths::startup`, GUI/Einlesen: `AnalyzeConfig::in_use`).
- `aria2c.exe` wird vor jedem Auftrag per SHA-256 geprüft, auch im zentralen Ordner, und nur als geprüfte Kopie
  aus einem eigenen, nur für Administratoren beschreibbaren Ordner gestartet.
- **Programmsuche:** Windows durchsucht bei `Command::new("name.exe")` zuerst den Ordner der laufenden exe. Deshalb
  Systemprogramme immer über `system::system_exe` bzw. `system::powershell_exe` (voller Pfad in
  `%SystemRoot%\System32`) starten, nie über den bloßen Namen.
- **Selbst-Update:** Version nur aus der GitHub-Weiterleitung des eigenen Repos und nur als `X.Y.Z`; nur aufwärts.
  Beim Tausch muss am Originalpfad immer eine startfähige exe liegen (Rückbenennung mit Wiederholung).

## egui/eframe 0.38 – Stolperfallen

- API von 0.38: `eframe::App::ui` zeichnet, `App::logic` läuft auch bei minimiertem Fenster (Events abholen,
  Schließen behandeln); Panels heißen `egui::Panel::bottom(..)`.
- Schließen während eines Laufs: erstes Schließen → `ViewportCommand::CancelClose`, Job abbrechen, nach dem Ende
  schließen. Ein zweites Schließen beendet sofort (Notausstieg).
- Ein Job endet immer mit `Event::Finished`. Bricht der Kanal ohne `Finished` ab, ist der Thread abgestürzt, und das
  wird als Fehler gemeldet.
- `TextEdit::desired_width` wirkt in einer nicht letzten `Grid`-Spalte nicht (Spaltenbreite bleibt klein). Pfadzeilen
  deshalb mit Right-to-Left-Layout und `desired_width(f32::INFINITY)`.
- Schriften (Segoe UI Variable bzw. Segoe UI, Semibold, Segoe Fluent Icons bzw. Segoe MDL2 Assets, Cascadia
  Mono/Consolas) werden zur Laufzeit aus `%SystemRoot%\Fonts` geladen und nicht eingebettet (Lizenz). Fehlt die
  Symbolschrift, zeigen die Knöpfe Text bzw. ▲ ▼ ✖ aus den egui-Schriften.
- Akzentfarbe aus `HKCU\…\Explorer\Accent\AccentPalette` wie bei Windows 11: hell „Dark1“, dunkel „Light2“.
- Titelleiste per `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)`, bei jedem Wechsel hell/dunkel.
- `ui.with_layout(right_to_left(…))` belegt die ganze Resthöhe; Zeilen mit Bedienelementen rechts deshalb über
  `row()` mit fester Höhe.
- `TextFormat::default()` hat graue Schrift (wirkt deaktiviert); in Knopf-Texten `Color32::PLACEHOLDER` setzen.
- Farben immer aus der Palette in `gui.rs` (Hell/Dunkel), keine festen `Color32`-Werte. Textfarben brauchen mindestens
  4,5 : 1 Kontrast gegen den jeweiligen Hintergrund.
- `RichText::strong()` ändert nur die Farbe; echtes Halbfett nur über die eigene Schriftfamilie.

## Windows/DISM – Stolperfallen

- `Mount-DiskImage`/`Get-DiskImage` scheitern mit „Falscher Parameter“ (0x80070057) bei ISOs auf Freigaben, die kein
  echtes SMB sind (z. B. Ordnerfreigaben von VMs), und bei komprimierten/verschlüsselten Dateien. Dann kopiert
  `analyze` die ISO als `quelle.iso` in den Arbeitsordner, bindet die Kopie ein und löscht sie danach.
- `dism /Mount-Image` scheitert, wenn der Mount-Ordner in OneDrive liegt (0x80070005 „Zugriff verweigert“, Export
  davor klappt noch) oder auf einer Netzfreigabe (0xc1420134). `system::work_dir_problem` prüft das vor `analyze`
  und `build`; die GUI schlägt dann `system::default_work_dir()` vor. `&` im Pfad ist unkritisch (geprüft).
- PowerShell 5.1 gibt ohne `[Console]::OutputEncoding = UTF8` die OEM-Codepage aus, dann werden Umlaute zu U+FFFD.
- Jedes Update in einem eigenen Ordner einspielen. Bei der Checkpoint-Suche im gemeinsamen Ordner scheitert DISM an
  MSU-Dateien über 4 GiB (0x80070057).
- DISM meldet „completed successfully“ auch dann, wenn ein Update nicht zutrifft oder schon enthalten ist. Deshalb
  vergleicht das Tool die Paketliste vor und nach jedem Update.
- Hängen gebliebene Mounts: `dism /Cleanup-Mountpoints`. Ruhezustand des Rechners während `/Unmount-Image /Commit`
  kann DISM stundenlang blockieren.
- .NET 3.5 offline aktiviert steht danach auf „Enable Pending“; abgeschlossen wird es im Setup.
- DISM API: Die Strukturen in `dismapi.h` sind `#pragma pack(1)` – `DismImageInfo` hat 140 Bytes, `DismPackage` 32.
  Natürliches Layout liefert Müll; deshalb liest `dismapi.rs` über feste Offsets. Es gibt keine Bindings im
  `windows`-Crate. `DismInitialize` einmal pro Prozess (deshalb ein Hilfsprozess je Schritt).
- Für Export-Image gibt es keine API-Funktion; StartComponentCleanup/ResetBase nur über das undokumentierte
  `_DismCleanImage` (Typ 4, Flag 1).
- Ein voller Datenträger zeigt sich beim Einspielen eines LCU als `0x80070070` oder `0x80070490` („Element nicht
  gefunden“); die Ursache steht dann in `dism.log` („ERROR_DISK_FULL“).

## Dynamic Update (WinRE, boot.wim, Setup) – Stolperfallen

- Reihenfolge nach Microsoft „Update Windows installation media with Dynamic Update“:
  - **WinRE** (einmal aus Edition 1, gleichzeitig zur eingebundenen Edition in `mount-re`): nur das Ziel-LCU
    (Servicing-Stack-Träger) → Safe OS DU (Pflicht, wenn angegeben) → Bereinigung mit ResetBase → Commit → Export in
    eine neue Datei → vor dem Speichern jeder Edition nach `Windows\System32\Recovery\winre.wim` kopieren
    (Attribute versteckt/System vorher entfernen, danach wieder setzen).
  - **install.wim** wie bisher; danach **boot.wim** (`mount-boot`, alle Indizes): LCU → Bereinigung → `setup.exe`/
    `setuphost.exe` aus dem Index mit `sources\setup.exe` sichern → Commit → alle Indizes exportieren.
  - WinRE und boot.wim bekommen **kein Checkpoint-Update** (nur die letzte Nicht-.NET-Datei, `media_target`): einzeln
    eingespielt scheitert KB5043080 in WinPE mit `0x80070057` („mismatched boot drive and win dir paths“), auch mit
    neuerem DISM; das Ziel-LCU allein geht. Microsofts Beispielskript macht es genauso.
  - **Setup DU**: `expand.exe <cab> -F:* <iso>\sources`, **danach** die gesicherten Setup-Programme aus boot.wim
    darüberkopieren (Version muss zur boot.wim passen).
  - Zuletzt die 2023-Bootdateien einsetzen und ihr Zertifikat protokollieren/prüfen.
- In WinRE und boot.wim ist `0x8007007E` beim LCU laut Microsoft bekannt → nur Warnung; ebenso `0x800F081E`.
  Im install.wim bleibt `0x8007007E` ein Fehler.
- **Keine Bootdateien aus boot.wim** (`bootmgfw.efi`, `bootmgr.efi`, `boot.stl`) aufs Medium kopieren, anders als
  Microsofts Beispielskript: Das wären 2011-signierte Dateien über den 2023-Dateien.
- .NET-Updates nur ins install.wim. Arten im Katalog: `Kind::SafeOs`, `Kind::SetupDu`; 25H2 hat keine eigenen
  DU-Titel (24H2-Titel nutzen), arm64- und Server-Ausgaben ausfiltern. Die GUI ordnet Dateien nur über die
  Katalog-Art zu; von Hand hinzugefügte .cab gehen ins install.wim.
- Hängende Einbindungen in `mount-re`/`mount-boot` räumt `prepare_work_dir` wie beim `mount`-Ordner auf.

## ISO-Writer testen (ohne Windows)

- `win11-iso-slipstream build-iso <Quellordner> <Ziel.iso> [--label NAME] [--efi-noprompt]`, Ergebnis einbinden und
  mit dem Original per `diff -r` vergleichen.
- Boot-Test in QEMU: BIOS mit `-machine pc -cdrom …`, UEFI mit `-machine q35` und OVMF.
- QEMU-Fallen bei Windows 11 26H2:
  - Die Standard-CPU `qemu64` führt zur Neustart-Schleife (fehlendes POPCNT/SSE4.2).
  - Mit `-cpu max` hängt der Start.
  - Funktioniert: `-cpu Nehalem`, ca. 2,8 GB RAM, `-smp 2`.

## Release

1. `version` in `Cargo.toml` erhöhen, `cargo build` (aktualisiert `Cargo.lock`), committen.
2. Warten, bis die CI auf `main` grün ist.
3. Annotiertes Tag `vX.Y.Z` setzen und pushen. Die CI prüft Tag gegen `Cargo.toml`, baut ohne Cache, baut auf einem
   Windows-Runner das MSI (WiX 5.0.2, `wix msi validate`) und legt das GitHub-Release mit exe, MSI und je einer
   SHA-256-Datei an. Das MSI übernimmt die Version aus `Cargo.toml` (nur `X.Y.Z`).

**Versionsregel (Vorgabe des Maintainers):** Patch-Versionen `vX.Y.Z` mit Z > 0 veröffentlicht die CI als
**Pre-Release**, nur `vX.Y.0` als volles Release. Das Programm-Update fragt `releases/latest` ab und bietet daher nur
volle Releases an.

Das Repository nutzt das SHA-256-Objektformat; `actions/checkout` ab v6.0.3 kommt damit zurecht. Dependabot prüft
montags Cargo und GitHub Actions; die Rust-Version in `build.yml` wird von Hand angehoben.

## Offene Punkte

- Windows-Installation von einer erzeugten ISO bis zum Desktop
- „Setup und Wiederherstellung aktualisieren“ und „UEFI-Start mit 2023-Zertifikat“ unter Windows (bisher nur
  Unit-Tests); UEFI-Start mit den 2023-Bootdateien
- Lauf auf x64-Hardware (bisher Windows 11 ARM64 mit x64-Image)
- Darstellung bei Skalierung über 100 %
- Wechsel Hell/Dunkel bei laufendem Programm
- MSI unter Windows: Installation, Rechte des Datenordners (`icacls`), Programm-Update per MSI (auch bei laufendem
  Programm), Upgrade, Downgrade-Sperre, Deinstallation samt `C:\ProgramData\win11-iso-slipstream` (auch: Ordner
  von einem Benutzer vorab angelegt, Unterordner während der Deinstallation durch eine Junction ersetzt – dann darf
  nichts außerhalb gelöscht werden), Rücksetzung zu weiter Rechte samt Inhalt, Richtlinie
  `DisableSelfUpdate`; x64-MSI auf Windows on ARM
