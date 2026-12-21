# Win11 ISO Slipstream

[![Build](https://github.com/BergischNRW/win11-iso-slipstream/actions/workflows/build.yml/badge.svg)](https://github.com/BergischNRW/win11-iso-slipstream/actions/workflows/build.yml)

*Windows tool (Rust/egui) that slipstreams updates (.msu/.cab) and .NET 3.5 into Windows 11 ISOs, removes unneeded editions and writes a bootable ISO – no ADK required. Documentation in German.*

Grafisches Werkzeug, das eine Windows-11-ISO auf den aktuellen Stand bringt und verkleinert:

- **Updates integrieren**: beliebig viele `.msu`- und `.cab`-Dateien auf einmal, Reihenfolge in der Liste festlegbar
- **Updates suchen**: das neueste kumulative Update und .NET-Update passend zu Build und Architektur der ISO im
  Microsoft Update Catalog finden, auswählen und herunterladen (mit aria2, Prüfsumme wird kontrolliert)
- **.NET Framework 3.5** direkt aus `sources\sxs` der ISO aktivieren
- **Editionen auswählen**: nicht benötigte Indexe werden entfernt
- **install.esd → install.wim** wird automatisch umgewandelt
- **Aufräumen**: Komponentenbereinigung mit `/ResetBase` und abschließender Neu-Export der WIM (entfernt ersetzte Dateien)
- **Setup und Wiederherstellung** (optional): kumulatives Update auch in WinRE und boot.wim, dazu Safe OS und Setup
  Dynamic Update – nach Microsofts Anleitung „Update Windows installation media with Dynamic Update“
- **UEFI-Start mit 2023-Zertifikat**: UEFI-Bootdateien des Mediums aus dem Image übernehmen, signiert über
  „Windows UEFI CA 2023“
- **Eigener ISO-Writer** (bootfähig für BIOS und UEFI, UDF 1.02). Das Windows ADK bzw. `oscdimg.exe` wird nicht benötigt.

Die Schritte entsprechen den Befehlen aus
[woshub.com – Add Updates into Windows Image](https://woshub.com/add-updates-into-windows-image/),
hier automatisiert und mit grafischer Oberfläche.

## Download und Installation

Unter [Releases](https://github.com/BergischNRW/win11-iso-slipstream/releases) gibt es das Programm in zwei Formen,
jeweils mit SHA-256-Prüfsumme (`.sha256`):

| Datei | Form |
|---|---|
| `win11-iso-slipstream-vX.Y.Z-x64.msi` | **Installation** nach `C:\Program Files\win11-iso-slipstream`, Eintrag im Startmenü und unter „Apps“. Für feste Arbeitsplätze und die Verteilung per Softwareverteilung (`msiexec /i <Datei> /qn /norestart`). |
| `win11-iso-slipstream-vX.Y.Z-x64.exe` | **Einzelne exe** ohne Installation, z. B. vom USB-Stick oder für einen schnellen Test. |

Beide Formen lassen sich nebeneinander nutzen und stören sich nicht. Weder das MSI noch die exe sind signiert, daher
kann Windows SmartScreen beim Öffnen einer aus dem Internet geladenen Datei warnen. Prüfsumme kontrollieren:
`Get-FileHash .\win11-iso-slipstream-vX.Y.Z-x64.msi -Algorithm SHA256`

**Ordner**

| | Installiert (MSI) | Einzelne exe |
|---|---|---|
| Programm | `C:\Program Files\win11-iso-slipstream` | wo die exe liegt |
| Hilfsprogramme (aria2) | `C:\ProgramData\win11-iso-slipstream\tools` | `<Arbeitsordner>\tools` |
| Update-Speicher (geladene .msu/.cab) | `C:\ProgramData\win11-iso-slipstream\updates` | `<Arbeitsordner>\downloads` |
| Programm-Updates (MSI, Prüfsumme, msiexec-Protokoll) | `C:\ProgramData\win11-iso-slipstream\programm` | – (die exe ersetzt sich selbst) |
| Standard-Arbeitsordner | `C:\ProgramData\win11-iso-slipstream\arbeit` | neben der Quell-ISO (`ISO-Arbeitsordner`) |

Das Programm erkennt die Installation am Registry-Wert `InstallDir` unter
`HKLM\SOFTWARE\BergischNRW\win11-iso-slipstream`, den das MSI schreibt: Läuft die exe aus genau diesem Ordner, gilt
die linke Spalte. Der Arbeitsordner lässt sich in beiden Formen ändern; installiert bleiben Hilfsprogramme und
Update-Speicher trotzdem zentral unter `C:\ProgramData\win11-iso-slipstream`. Bis Version 0.5 lag aria2 unter
`%LOCALAPPDATA%\win11-iso-slipstream\tools`; diesen Ordner löscht das Programm beim Start einmalig.

**Rechte**: Unter `C:\ProgramData` dürfen auch normale Benutzer Ordner anlegen. Das installierte Programm legt
`C:\ProgramData\win11-iso-slipstream` deshalb beim Start selbst an, und zwar direkt mit eingeschränkten Rechten:
Besitzer Administratoren, Vollzugriff nur für SYSTEM und Administratoren, keine Vererbung von `C:\ProgramData`
(SDDL `O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`). Gibt es den Ordner schon, prüft es ihn: Ist er eine Junction oder
symbolische Verknüpfung oder gehört er weder SYSTEM noch den Administratoren, bricht das Programm mit einer Meldung
ab und benutzt ihn nicht. Dasselbe gilt für die Unterordner `tools`, `updates`, `programm` und `arbeit`. Geprüft
und gesetzt wird über ein offenes Handle, sodass sich der Ordner dazwischen nicht austauschen lässt. Weichen
Besitzer oder Rechte ab, setzt das Programm sie zurück, in `tools`, `updates` und `programm` samt Inhalt; sonst
bleibt alles unverändert. Bei der einzelnen exe liegen `tools` und `downloads` im Arbeitsordner. `aria2c.exe` wird
in beiden Formen per SHA-256 geprüft und als ebenfalls geprüfte Kopie aus einem eigenen Ordner unter
`%SystemRoot%\Temp` gestartet, den nur SYSTEM und Administratoren ändern dürfen.

**Deinstallation** über „Apps“ bzw. `msiexec /x`. Sie entfernt Programm, Startmenü-Eintrag, Registry-Werte und den
**kompletten Ordner `C:\ProgramData\win11-iso-slipstream`** samt Update-Speicher und Standard-Arbeitsordner – sofern
das Programm ihn seit der letzten Installation geprüft hat (Registry-Wert `DataDirVerified`, setzt das Programm beim
Start). Einen Ordner, den ein Benutzer vorab angelegt hat, löscht sie so nicht. Wurde das Programm nach einem
Update per MSI noch nicht gestartet, bleibt der Ordner bei der Deinstallation stehen. Vorher
das Programm schließen; es darf kein Image eingebunden sein (sonst lassen sich die Dateien im Mount-Ordner nicht
löschen – dann zuerst `dism /Cleanup-Mountpoints`). Ein selbst gewählter Arbeitsordner außerhalb bleibt erhalten.
Bei einem Update auf eine neuere Version (MSI über MSI) bleibt der Ordner bestehen.

## Voraussetzungen

| | |
|---|---|
| Betriebssystem | Windows 10/11 (DISM ist Bestandteil von Windows; ist das Windows ADK installiert, nutzt das Tool dessen DISM API) |
| Rechte | Administrator (das Programm fordert sie beim Start an) |
| Speicherplatz | ca. das Dreifache der ISO-Größe im Arbeitsordner, mit großen kumulativen Updates mehr (im Test belegte das Einspielen eines LCU von 4,7 GB bis zu 26 GB; unter 30 GB frei warnt das Tool) |
| Unterstützte ISOs | Windows 11 (install.wim oder install.esd; geteilte install.swm nicht) |

## Bedienung

1. **Quell-ISO** wählen („Durchsuchen“ oder ins Fenster ziehen). Arbeitsordner und Ziel-ISO werden vorbelegt und
   lassen sich unter „Arbeitsordner und Ziel“ ändern.
2. **ISO einlesen**: Die ISO wird ohne Laufwerksbuchstaben eingebunden (kein Explorer-Fenster), ihr Inhalt in `<Arbeitsordner>\iso` kopiert und die Editionen angezeigt.
   Lässt sich die ISO am Ort nicht einbinden (z. B. auf Ordnerfreigaben von VMs oder als komprimierte Datei), wird
   sie zuerst in den Arbeitsordner kopiert und die Kopie danach wieder gelöscht.
3. **Editionen** anhaken, die erhalten bleiben sollen.
4. **Updates** suchen lassen („Im Katalog suchen“, Auswahl anhaken, „Ausgewählte herunterladen“) und/oder eigene
   Dateien hinzufügen („Hinzufügen“ oder Drag & Drop), mit den Pfeilen sortieren (erscheinen beim Überfahren einer Zeile): Servicing Stack Update (SSU) vor
   dem kumulativen Update; bei Checkpoint-Updates zuerst das Checkpoint-Update. Aus dem Katalog geladene Dateien
   sind als Checkpoint, Kumulativ oder .NET markiert. Checkpoint- und kumulatives Update eines Downloads bilden eine
   Gruppe (gemeinsame Linie, ein ✕) und werden nur zusammen verschoben oder entfernt. Ist „Setup und
   Wiederherstellung aktualisieren“ eingeschaltet, sucht der Katalog zusätzlich Safe OS und Setup Dynamic Update;
   diese Dateien sind als „Safe OS“ bzw. „Setup“ markiert und stehen jeweils einzeln.
5. **Optionen** prüfen und **ISO aktualisieren** starten.

Der Hauptknopf unten rechts zeigt jeweils den nächsten Schritt („ISO einlesen“, dann „ISO aktualisieren“, während
eines Vorgangs „Abbrechen“). Links daneben stehen der laufende Schritt mit Fortschritt bzw. das Ergebnis. Das
Protokoll klappt über „Protokoll“ auf und öffnet sich bei einem Fehler von selbst.

Der Arbeitsordner darf leer oder neu sein. Bereits vorhandene Ordner leert das Tool nur, wenn sie die Markierungsdatei
`.win11-iso-slipstream` enthalten, also von einem früheren Lauf stammen. Nach einem Lauf muss die ISO erneut eingelesen werden.

Der Arbeitsordner muss auf einem **lokalen Laufwerk außerhalb von OneDrive** liegen: In OneDrive-Ordnern (auch
Desktop und Dokumente, wenn OneDrive sie sichert) verweigert DISM das Einbinden mit „Zugriff verweigert“
(0x80070005), auf Netzwerkfreigaben mit Fehler 0xc1420134. Das Tool lehnt solche Ordner deshalb vor dem Einlesen ab
und schlägt in diesem Fall `C:\ISO-Arbeitsordner` vor. Erkannt werden Netzwerkpfade (`\\server\…`), die
OneDrive-Ordner aus den Umgebungsvariablen `OneDrive*` und Ordner mit Attributen des Windows-Cloud-Filters (andere
Cloud-Dienste). Über einen Laufwerksbuchstaben verbundene Netzlaufwerke erkennt es nicht.

Protokolle: `protokoll.log` (Programm) und `dism.log` (DISM) im Arbeitsordner. DISM legt seine Arbeitsdateien in
`<Arbeitsordner>\scratch` ab.

Ist der Hauptknopf ausgegraut, steht links in der Statusleiste und beim Überfahren, was noch fehlt.

Die Oberfläche ist an die Windows-11-Einstellungen angelehnt und folgt automatisch der Windows-Einstellung für helle
bzw. dunkle Apps (auch die Titelleiste). Knöpfe und Schalter nutzen die Akzentfarbe des Systems. Schriften und Symbole
kommen aus dem Windows-Schriftordner und sind nicht im Programm enthalten: Segoe UI Variable (sonst Segoe UI),
Segoe Fluent Icons (Windows 10: Segoe MDL2 Assets), im Protokoll Cascadia Mono bzw. Consolas.

**Optionen**

| Schalter | Standard | Wirkung |
|---|---|---|
| .NET Framework 3.5 aktivieren | an | NetFx3 aus `sources\sxs` in jeder Edition |
| Komponentenbereinigung (/ResetBase) | an | kleinere install.wim; Updates danach nicht mehr deinstallierbar |
| Setup und Wiederherstellung aktualisieren | aus | WinRE, boot.wim und Setup-Dateien des Mediums (siehe unten); dauert deutlich länger |
| UEFI-Start mit 2023-Zertifikat | an | UEFI-Bootdateien des Mediums mit „Windows UEFI CA 2023“ (aus: wie in der Quell-ISO) |
| UEFI-Start ohne Tastendruck | aus | `efisys_noprompt.bin` statt `efisys.bin` |

**Setup und Wiederherstellung aktualisieren** (Schalter, standardmäßig aus)
- **WinRE** (`Windows\System32\Recovery\winre.wim` in install.wim) wird einmal aus der ersten Edition kopiert und
  bearbeitet: kumulatives Update (es bringt den Servicing Stack mit), danach das Safe OS Dynamic Update (Pflicht, wenn angegeben), Komponentenbereinigung
  mit `/ResetBase` und Export in eine neue, kleinere Datei. Diese Fassung ersetzt vor dem Speichern WinRE in jeder
  Edition (Attribute versteckt/System bleiben erhalten).
- **boot.wim**: in jedem Index kumulatives Update, Bereinigung mit `/ResetBase`, danach alle Indizes
  neu exportieren. Aus dem Index mit `sources\setup.exe` (normal Index 2) sichert das Tool `setup.exe` und, falls
  vorhanden, `setuphost.exe`.
- **Setup Dynamic Update**: wird mit `expand.exe <cab> -F:* <ISO-Inhalt>\sources` entpackt. Danach kommen die
  gesicherten `setup.exe`/`setuphost.exe` aus boot.wim nach `sources`, weil ihre Version zur boot.wim passen muss.
- Die Bootdateien aus boot.wim (`bootmgfw.efi`, `bootmgr.efi`, `boot.stl`) kopiert das Tool – anders als Microsofts
  Beispielskript – **nicht** aufs Medium: Das wären 2011-signierte Dateien, die die 2023-Bootdateien wieder
  überschreiben würden.
- WinRE und boot.wim bekommen wie in Microsofts Beispielskript **nur das letzte kumulative Update** der Liste (die
  letzte Nicht-.NET-Datei), keine Checkpoint-Updates: Einzeln eingespielt scheitert ein Checkpoint-Update in WinPE,
  wenn das Image schon neuer ist (getestet mit KB5043080: `0x80070057`). Ist ein Medium älter als das
  Checkpoint-Update, bricht das kumulative Update in WinRE/boot.wim vermutlich mit einer Fehlermeldung ab (nicht
  getestet); dann „Setup und Wiederherstellung aktualisieren“ ausschalten.
- .NET-Updates gehen nur ins install.wim. In WinRE und boot.wim gelten zwei Meldungen nur als Warnung:
  `0x8007007E` beim kumulativen Update (laut Microsoft bekannt) und „nicht zutreffend“ (`0x800F081E`).
- Steht kein kumulatives Update in der Liste, werden WinRE und boot.wim nur bereinigt (WinRE ggf. mit dem Safe OS
  Dynamic Update).
- **Von Hand hinzugefügte `.cab`-Dateien** haben keine Art und gehen wie bisher ins install.wim. Safe OS und Setup
  Dynamic Update werden nur als solche erkannt, wenn sie über die Katalogsuche geladen wurden (in der Kommandozeile:
  `--safe-os` bzw. `--setup-du`).
- Zeitbedarf in einem Testlauf (eine Edition): WinRE etwa 4,5 min, boot.wim etwa 9 min, Setup Dynamic Update wenige
  Sekunden – zusätzlich zur Bearbeitung von install.wim. Der Platzbedarf ist nicht gemessen.

**UEFI-Start mit 2023-Zertifikat** (Schalter, standardmäßig an)
- Hintergrund: Die Microsoft-Zertifizierungsstelle „Microsoft Windows Production PCA 2011“, über die die Bootdateien
  bisheriger Windows-Medien signiert sind, ist am 19.10.2026 abgelaufen; Nachfolger ist „Windows UEFI CA 2023“
  (Microsoft KB5025885 und KB5132953). Geräte, die das 2011-Zertifikat gesperrt haben, starten nur Medien mit
  2023-Zertifikat; Geräte ohne das 2023-Zertifikat in der Firmware nur Medien mit 2011-Zertifikat.
- Bei den geprüften Windows-11-ISOs sind `efi\boot\bootx64.efi` und die Bootmanager in `efisys*.bin` nur über die
  2011-Stelle signiert. install.wim enthält die 2023-Fassungen. Mit dem Schalter kopiert das Tool aus der ersten
  Edition (nach den Updates) `Windows\Boot\EFI_EX\bootmgfw_EX.efi` → `efi\boot\bootx64.efi` sowie
  `Windows\Boot\DVD_EX\EFI\en-US\efisys_EX.bin` bzw. `efisys_noprompt_EX.bin` → `efi\microsoft\boot\efisys.bin`
  bzw. `efisys_noprompt.bin`. Fehlt eine dieser Dateien im Image, bricht der Lauf mit einer Meldung ab (kein stilles
  Zurückfallen). Wird sonst keine Edition bearbeitet, bindet das Tool die erste Edition nur schreibgeschützt ein.
- `cdboot*.efi` und `bootmgr.efi` im Wurzelordner bleiben unverändert: Der UEFI-Start der ISO läuft über den
  Bootmanager in `efisys.bin`, der die Startkonfiguration selbst liest; für `bootmgr.efi` liefert das Image keine
  2023-Fassung.
- Vor dem Schreiben der ISO protokolliert das Tool, über welche Stelle `bootx64.efi`, `efisys.bin` und
  `efisys_noprompt.bin` signiert sind (Namen im Authenticode-Block, bei `efisys*.bin` der eingebetteten PE-Datei; die
  Signatur selbst wird nicht geprüft). Mit eingeschaltetem Schalter ist eine Datei ohne 2023-Zertifikat ein Fehler.

**Programm-Update**
- Beim Start prüft das Programm im Hintergrund, ob es auf GitHub ein neueres Release gibt. Vorabversionen
  (Pre-Releases, dazu gehören alle Patch-Versionen X.Y.Z mit Z > 0) werden ignoriert. Wenn ja, erscheint oben ein
  Hinweis. Laden und Installieren ist nur möglich, solange kein Vorgang läuft.
- **Einzelne exe** („Herunterladen und neu starten“): Das Programm lädt die exe und ihre `.sha256` aus dem Release,
  vergleicht die Prüfsumme, ersetzt sich selbst (die alte Datei wird kurz zu `<Name>.old` und danach gelöscht) und
  startet die neue Version.
- **Installiert** („Herunterladen und installieren“): Das Programm lädt das MSI und seine `.sha256` nach
  `C:\ProgramData\win11-iso-slipstream\programm` und vergleicht die Prüfsumme. Dann startet es einen unsichtbaren
  PowerShell-Hilfsprozess und beendet sich. Der Hilfsprozess wartet auf das Programmende, installiert das MSI mit
  `msiexec /i … /passive /norestart /l*v …` (Fortschrittsanzeige ohne Rückfragen, Protokoll neben dem MSI) und
  startet bei Erfolg (Code 0 oder 3010) die neue Version.
- Die Prüfsumme stammt aus demselben Release wie exe bzw. MSI. Sie erkennt beschädigte Downloads, schützt aber
  **nicht** gegen ein manipuliertes Release.
- Abschalten für einen Start: Programm mit `--no-update-check` starten, z. B. über eine Verknüpfung.
- **Abschalten per Richtlinie** (z. B. wenn eine Softwareverteilung die Updates übernimmt): DWORD
  `DisableSelfUpdate = 1` unter `HKLM\SOFTWARE\Policies\BergischNRW\win11-iso-slipstream`. Dann fragt das Programm
  GitHub gar nicht ab und vermerkt im Protokoll „Programm-Updates werden zentral verwaltet“. Gilt für MSI und
  einzelne exe.

  ```text
  reg add "HKLM\SOFTWARE\Policies\BergischNRW\win11-iso-slipstream" /v DisableSelfUpdate /t REG_DWORD /d 1 /f
  ```

**Update-Suche**
- Quelle ist der [Microsoft Update Catalog](https://www.catalog.update.microsoft.com). Er hat keine offizielle
  Schnittstelle; das Tool wertet die Suchseite aus. Ändert Microsoft den Seitenaufbau, kann die Suche ausfallen –
  Updates lassen sich dann weiterhin von Hand hinzufügen.
- Angeboten wird je Art nur das neueste Update (ohne Vorschau-Updates). Mit „Setup und Wiederherstellung
  aktualisieren“ kommen Safe OS und Setup Dynamic Update (x64, ohne Server-Ausgaben) dazu; gesucht wird unter der
  Windows-Version des kumulativen Updates, ersatzweise unter 24H2 (25H2 hat keine eigenen Titel). Scheitert diese
  Suche, gibt es nur eine Warnung. Ist das kumulative Update nicht neuer als der
  Stand der ISO, ist es nicht vorausgewählt. Nötige Checkpoint-Updates (ab 24H2) kommen automatisch mit und stehen
  in der Liste vor dem kumulativen Update.
- Downloads landen im **Update-Speicher** (einzelne exe: `<Arbeitsordner>\downloads`, installiert:
  `C:\ProgramData\win11-iso-slipstream\updates`) und bleiben dort für weitere Läufe. Liegt eine Datei schon dort
  und stimmt ihre Prüfsumme, wird sie wiederverwendet. Jede Datei wird per SHA-1 gegen die Angabe des Katalogs
  geprüft; nur `https`-Adressen von Microsoft-Servern werden akzeptiert.
- **Update-Speicher aufräumen**: Ein kumulatives Update ist mehrere GB groß, der Speicher wächst also jeden Monat.
  Die Datei `.zuletzt-genutzt` im Update-Speicher hält je Datei den Tag der letzten Nutzung fest (Download,
  Wiederverwendung oder Einspielen; Dateien ohne Eintrag zählen mit ihrem Änderungsdatum). Update-Dateien, die seit
  **90 Tagen** nicht genutzt wurden, löscht das Programm samt `.aria2`-Resten – installiert beim Start, in beiden
  Formen beim Einlesen einer ISO, nie während eines Vorgangs – und protokolliert das. Dateien, die in der
  Update-Liste stehen bzw. beim CLI-Befehl `run` angegeben sind, gelten dabei als genutzt und bleiben. Unter „Arbeitsordner und Ziel“
  zeigt die Zeile „Update-Speicher“ die belegte Größe; „Leeren“ löscht nach einer Rückfrage alle geladenen
  Update-Dateien (während eines Vorgangs gesperrt). Andere Dateien in diesem Ordner fasst das Programm nicht an.
- Beim Aktualisieren legt das Tool jede Update-Datei in einen eigenen Ordner unter `<Arbeitsordner>\updates` – als
  Hardlink, wenn Update-Speicher und Arbeitsordner auf demselben Laufwerk liegen, sonst als Kopie.
- Für schnelle Downloads lädt das Tool beim ersten Mal [aria2](https://github.com/aria2/aria2) 1.37.0 (GPL-2.0)
  vom offiziellen GitHub-Release in den Ordner für Hilfsprogramme (siehe „Ordner“). Die ZIP-Datei und `aria2c.exe`
  werden per SHA-256 geprüft (Wert identisch mit dem winget-Manifest von Microsoft). aria2 wird nicht mit diesem
  Projekt verteilt. Ist aria2 nicht verfügbar, lädt das Tool mit `curl.exe` aus Windows (eine Verbindung).
- HTTP-Abrufe laufen über PowerShell bzw. Windows-Komponenten, damit Proxy- und Zertifikatseinstellungen von
  Windows gelten.

**Praxis-Hinweise**
- Den Rechner während eines Laufs nicht in den Standby schicken. Im Test blieb `/Unmount-Image /Commit` nach
  einem Standby dauerhaft hängen. Abhilfe: Programm beenden, dann in einer Admin-Konsole
  `dism /Unmount-Image /MountDir:<Arbeitsordner>\mount /Discard` und `dism /Cleanup-Mountpoints` ausführen
  und den Lauf neu starten.
- Virenscanner und Windows-Suche greifen auf die eingebundenen Images zu und bremsen DISM, am stärksten beim
  Speichern einer Edition. Für Microsoft Defender gibt es eine eng gefasste Ausnahme, siehe „Microsoft Defender“
  unten. Den Arbeitsordner nicht in die Windows-Suche aufnehmen.
- „Abbrechen“ wirkt beim Einbinden nach kurzer Zeit. Ein Update, das gerade eingespielt wird, bricht DISM nur in
  manchen Phasen ab, sonst läuft es zu Ende (im Test bis zu 22 Minuten). Hart beendet wird DISM nie, das würde das
  eingebundene Image beschädigen. Danach verwirft das Tool die Änderungen an der Edition und hängt sie aus.
- Bei Windows 11 ab 24H2 mit Checkpoint-Updates das Checkpoint-Update **vor** dem aktuellen kumulativen Update
  in die Liste stellen. Das Tool spielt jede Datei einzeln aus einem eigenen Ordner ein, weil DISM sonst beim
  Durchsuchen des Ordners an MSU-Dateien über 4 GiB scheitert (`0x80070057`, „file too big“).

**Microsoft Defender**

Beim Speichern einer Edition liest DISM jede Datei im eingebundenen Image, und der Echtzeitschutz prüft jede davon
beim Öffnen. Das kann aus wenigen Minuten eine halbe Stunde oder mehr machen; im Extremfall wirkt das Tool, als ob
es hängt. Die Dateien öffnet dabei das Tool selbst (DISM läuft in einem Hilfsprozess des Tools). Prozess-Ausschlüsse
für `dism.exe` oder `DismHost.exe` helfen deshalb nicht.

Messung auf einem Testsystem (Windows 11 ARM64, Defender aktiv, gleicher Lauf mit drei Updates, .NET 3.5,
Bereinigung sowie Setup und Wiederherstellung):

| | ohne Ausnahme | mit Ausnahme unten |
|---|---|---|
| Edition speichern | 22–28 min | 6,5 min |
| ganzer Lauf | 52–60 min | 34 min |
| Prüfzeit von Defender im Arbeitsordner (Leistungsaufzeichnung, summiert über alle Threads) | 1.177 s | 59 s |

Empfohlen ist eine **kontextbezogene Ausnahme**: nur die drei Mount-Ordner und nur für Zugriffe durch das Tool.
Alles andere im Arbeitsordner (ISO-Kopie, Updates, Protokolle) prüft Defender weiter; greift ein anderes Programm
auf die Mount-Ordner zu, wird es ebenfalls geprüft. Für die MSI-Installation mit Standardordner lauten die Einträge:

```
C:\ProgramData\win11-iso-slipstream\arbeit\mount\:{PathType:folder,Process:"C:\Program Files\win11-iso-slipstream\win11-iso-slipstream.exe"}
C:\ProgramData\win11-iso-slipstream\arbeit\mount-re\:{PathType:folder,Process:"C:\Program Files\win11-iso-slipstream\win11-iso-slipstream.exe"}
C:\ProgramData\win11-iso-slipstream\arbeit\mount-boot\:{PathType:folder,Process:"C:\Program Files\win11-iso-slipstream\win11-iso-slipstream.exe"}
```

- Lokal setzen (Admin-PowerShell): `Add-MpPreference -ExclusionPath '<Eintrag>'`, entfernen mit
  `Remove-MpPreference -ExclusionPath '<Eintrag>'`. Verwaltete Geräte: als Pfad-Ausschluss über die Verwaltung
  (z. B. Intune oder Gruppenrichtlinie) verteilen; dass das Format über jeden dieser Wege angenommen wird, ist nicht
  getestet. Die App „Windows-Sicherheit“ zeigt kontextbezogene Ausnahmen nicht an.
- Voraussetzung laut Microsoft: Defender ist der aktive Virenscanner, Plattform 4.18.2205.7 oder neuer.
- Anderer Arbeitsordner: die drei Pfade anpassen. Einzelne exe: `Process` auf den Pfad der exe setzen und die exe
  in einen Ordner legen, in den nur Administratoren schreiben können – sonst könnte ein anderes Programm unter
  ihrem Namen die Ausnahme nutzen. Bei der MSI-Installation ist das durch `C:\Program Files` erfüllt.
- Andere Virenscanner oder EDR-Produkte brauchen eine vergleichbare Ausnahme; getestet ist nur Defender.

## Ablauf intern

DISM wird über die **DISM API** (`dismapi.dll`) angesprochen: aus dem Windows ADK, falls installiert, sonst aus
`System32`. Jeder Schritt läuft in einem eigenen Hilfsprozess (das Programm startet sich selbst mit `dism-api …`),
damit ein Fehler in der DLL die Oberfläche nicht mitreißt. Nur der Export läuft weiter über `dism.exe`, weil die API
dafür keine Funktion hat. Die Tabelle nennt die entsprechenden dism.exe-Befehle zum Nachvollziehen.

| Schritt | Befehl (API-Funktion) |
|---|---|
| ISO einbinden | `Mount-DiskImage -NoDriveLetter` (PowerShell), Inhalt über den Volume-Pfad kopieren, `Dismount-DiskImage` |
| Editionen lesen | `dism /Get-WimInfo /WimFile:…` (`DismGetImageInfo`) |
| Editionen behalten / ESD → WIM | `dism /Export-Image /SourceImageFile:install.(esd\|wim) /SourceIndex:n /DestinationImageFile:install_neu.wim /Compress:max /CheckIntegrity` |
| Je Edition einbinden | `dism /Mount-Image /ImageFile:install.wim /Index:n /MountDir:…` (`DismMountImage`) |
| OS-Updates | `dism /Image:… /Add-Package /PackagePath:…` (`DismAddPackage`, je Datei, in Listenreihenfolge) |
| Aufräumen | `dism /Image:… /Cleanup-Image /StartComponentCleanup /ResetBase` (`_DismCleanImage`, nicht dokumentiert) |
| .NET 3.5 | `dism /Image:… /Enable-Feature /FeatureName:NetFx3 /All /LimitAccess /Source:…\sources\sxs` (`DismEnableFeature`) |
| .NET-Updates | `dism /Image:… /Add-Package /PackagePath:…` (`DismAddPackage`, Dateien mit `-ndp` im Namen) |
| WinRE (Schalter) | Kopie von `winre.wim` einbinden, `/Add-Package` (Updates, Safe OS DU), Bereinigung, `/Commit`, `/Export-Image`; vor dem Speichern jeder Edition zurückkopieren |
| Speichern | `dism /Unmount-Image /MountDir:… /Commit` (`DismUnmountImage`, bei Fehler verwerfen) |
| Verkleinern | alle Indexe erneut per `/Export-Image` in eine neue install.wim |
| boot.wim (Schalter) | je Index einbinden, `/Add-Package`, Bereinigung, `setup.exe` sichern, `/Commit`; alle Indexe per `/Export-Image` neu |
| Setup DU (Schalter) | `expand.exe <cab> -F:* …\sources`, danach `setup.exe`/`setuphost.exe` aus boot.wim |
| Bootdateien 2023 | Dateien aus der ersten Edition (`Windows\Boot\…`) nach `efi\…` kopieren, Zertifikat protokollieren |
| ISO schreiben | eigener Writer (siehe unten) |

Die Reihenfolge folgt Microsofts Anleitung „Update Windows installation media with Dynamic Update“:
OS-Updates → Bereinigung → .NET 3.5 → .NET-Updates. .NET 3.5 hinterlässt im Offline-Image ausstehende
Vorgänge, danach scheitert jede Bereinigung mit `0x800f0806` (im Test bestätigt). .NET-Updates erkennt das
Tool am Dateinamen (`-ndp`, z. B. `…-x64-ndp481_….msu`) und spielt sie automatisch nach .NET 3.5 ein.
Meldet die Bereinigung trotzdem `0x800f0806`, wird das wie in Microsofts Beispielskript nur als Warnung
protokolliert. Updates, die für eine Edition nicht zutreffen (`0x800f081e`), werden protokolliert und übersprungen.
Nach jedem eingespielten Update vergleicht das Tool die Paketliste des Images (`DismGetPackages`; anders als
`dism /Get-Packages` enthält sie auch die Features-on-Demand-Pakete) mit dem Stand
davor und protokolliert neue, geänderte und entfernte Pakete (höchstens 20 Zeilen, Rest als Anzahl). Bleibt die Liste
unverändert, erscheint ein Hinweis: DISM meldet auch dann „erfolgreich“, wenn ein Update bereits enthalten oder laut
Update-Metadaten nicht zutreffend ist. Kann die Paketliste nicht gelesen werden, gibt es nur eine Warnung, der Lauf geht weiter.

## ISO-Writer

`src/iso.rs` erzeugt dasselbe Layout wie `oscdimg -m -o -u2 -udfver102` mit BIOS- und UEFI-Boot-Eintrag:
ISO 9660 nur als Brücke (README.TXT), alle Dateien im UDF-1.02-Dateisystem (auch Dateien > 4 GB),
El Torito mit `boot\etfsboot.com` (BIOS) und `efi\microsoft\boot\efisys.bin` (UEFI). Optional
lässt sich `efisys_noprompt.bin` verwenden, dann startet UEFI ohne „Press any key to boot from CD or DVD“.

Für Tests auf dem Mac lässt sich der Writer auch ohne Oberfläche aufrufen:

```bash
win11-iso-slipstream build-iso <Quellordner> <Ziel.iso> --label CPBA_X64FRE_DE-DE_DV9
```

(Unter Windows ist die Konsolenausgabe des GUI-Programms nicht sichtbar.)

Der ganze Ablauf lässt sich unter Windows auch ohne Oberfläche starten (Protokoll in `protokoll.log`):

```text
win11-iso-slipstream run --iso <Quell.iso> --work <Arbeitsordner> --out <Ziel.iso> --keep 1,6
    [--update <Datei>]... [--netfx3] [--cleanup] [--efi-noprompt] [--label NAME]
    [--media-update [--safe-os <cab>]... [--setup-du <cab>]...] [--boot-2011]
win11-iso-slipstream search --iso <Quell.iso> --work <Arbeitsordner> [--media-update] [--download]
```

`--media-update` entspricht „Setup und Wiederherstellung aktualisieren“, `--boot-2011` schaltet „UEFI-Start mit
2023-Zertifikat“ aus (Standard wie in der Oberfläche: an).

## Bauen

Entwicklung auf dem Mac, Ziel ist Windows (x86-64):

```bash
rustup target add x86_64-pc-windows-gnu
brew install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
```

Ergebnis: `target/x86_64-pc-windows-gnu/release/win11-iso-slipstream.exe`. Die Datei ist eigenständig, eine Installation ist nicht nötig.
Unter Windows selbst genügt `cargo build --release`.

Das MSI-Paket entsteht unter Windows mit [WiX Toolset](https://wixtoolset.org) 5.0.2 aus
`installer/win11-iso-slipstream.wxs` (.NET SDK nötig):

```text
dotnet tool install --global wix --version 5.0.2
wix extension add -g WixToolset.Util.wixext/5.0.2
wix build installer\win11-iso-slipstream.wxs -arch x64 -ext WixToolset.Util.wixext ^
    -d Version=0.6.0 -d ExePath=<Pfad>\win11-iso-slipstream.exe -o win11-iso-slipstream-v0.6.0-x64.msi
wix msi validate win11-iso-slipstream-v0.6.0-x64.msi
```

Tests: `cargo test`. Dazu gehört ein Rundlauf-Test, der eine ISO schreibt und mit einem eigenen UDF-Leser zurückliest.

### Automatischer Build auf GitHub

`.github/workflows/build.yml` läuft bei jedem Push auf `main`, bei Pull Requests und von Hand: Formatierung,
Tests, Clippy (Windows-Ziel, Warnungen = Fehler) und Release-Build mit Rust 1.100.1 und MinGW unter Ubuntu.
Ein zweiter Job baut daraus auf einem Windows-Runner (`windows-2025`) mit WiX 5.0.2 das MSI und prüft es mit
`wix msi validate`. exe und MSI samt Prüfsummen liegen danach als Artefakte am Lauf.
Abhängigkeiten und Build-Ergebnisse werden zwischengespeichert (`actions/cache`, Schlüssel: Rust-Version +
`Cargo.lock`). Releases über ein Tag bauen ohne Cache von Grund auf neu.

Dependabot (`.github/dependabot.yml`) prüft jeden Montag die Rust-Abhängigkeiten und die GitHub Actions und öffnet
für neue Versionen Pull Requests, die der Workflow automatisch baut und testet. Die Rust-Version selbst
(`RUST_VERSION` in `build.yml`) wird nicht überwacht und von Hand angehoben.

Neue Version veröffentlichen:

1. `version` in `Cargo.toml` erhöhen (z. B. `0.2.0`), `cargo build` ausführen (aktualisiert `Cargo.lock`), committen.
2. Tag setzen und pushen: `git tag v0.2.0` und `git push origin main v0.2.0`.
3. Der Workflow prüft, ob Tag und `Cargo.toml` übereinstimmen, baut und legt das Release mit .exe, .msi und
   Prüfsummen an.

Patch-Versionen (`vX.Y.Z` mit Z > 0, z. B. `v0.3.1`) erscheinen als **Pre-Release**, nur `vX.Y.0` als volles
Release. Das Programm-Update bietet ausschließlich volle Releases an; Patch-Versionen gibt es nur über die
Release-Seite.

## Teststand

| Bereich | Stand |
|---|---|
| ISO-Writer | Win11-26H2-ISO (DE) neu gebaut: unter macOS und Windows als UDF eingebunden, alle 1067 Dateien bitgleich; Boot in QEMU (BIOS, UEFI, UEFI ohne Tastendruck) bis zum Windows-Setup |
| DISM-Ablauf | Windows 11 (ARM64) mit x64-Image, Edition Pro: kumulatives Update 26300.9457 → 26300.9974, .NET 3.5, .NET 4.8.1-Rollup, Bereinigung und neue ISO fehlerfrei; Ergebnis per Paketliste gegengeprüft |
| DISM API | derselbe Ablauf über die DISM API (Hilfsprozess, DLL aus dem Windows ADK) fehlerfrei; Ergebnis mit dism.exe gegengeprüft (Build 26300.9974, keine ersetzten Pakete übrig, .NET 3.5 „Enable Pending“); Abbruch beim Einbinden greift, verwaiste Einbindung danach aufgeräumt; `install.esd` lesbar |
| Oberfläche | Windows 11 (ARM64-VM): Einlesen, Update-Suche und Download, Abbruch und Schließen; helle und dunkle Darstellung |
| Setup und Wiederherstellung, 2023-Bootdateien | Gesamtlauf unter Windows (26H2, Build 26300.9457, eine Edition) mit kumulativem Update, Safe OS und Setup Dynamic Update fehlerfrei; danach geprüft: boot.wim und WinRE auf dem neuen Stand, `setup.exe` passt zur boot.wim, Bootdateien mit „Windows UEFI CA 2023“. Start in QEMU bis zur Spracheinstellung von Windows Setup: BIOS, UEFI, UEFI mit Secure Boot und 2023-Zertifikat in der Firmware; mit nur 2011 in der Firmware wird die ISO wie erwartet abgewiesen. Echte Hardware: nicht getestet |
| MSI-Installation (ab 0.6.0) | Unter Windows 11 (ARM64, x64-MSI per Emulation) mit WiX 5.0.2 gebaut, `wix msi validate` nur mit den erwarteten Warnungen ICE61 (gleiche Version ersetzt frühere) und ICE69 (Verknüpfung in eigener Komponente); Installation, Startmenü-Eintrag, Rechte des Datenordners (nur SYSTEM und Administratoren, Vererbung getrennt), Upgrade auf eine höhere Version (auch bei geöffnetem Programm, das dabei weiterläuft), Downgrade-Sperre und Deinstallation samt Datenordner geprüft; ein vorab von einem Benutzer angelegter oder umgeleiteter Datenordner wird abgelehnt und bei der Deinstallation nicht angefasst. ISO-Gesamtlauf im Datenordner (Standard-Arbeitsordner) fehlerfrei, Ergebnis wie oben; CI-Bau des MSI samt `wix msi validate` erfolgreich. Programm-Update per MSI aus dem Release 0.6.0 (installierte Testversion 0.5.9): MSI geladen, Prüfsumme kontrolliert, installiert, neue Version gestartet; danach nur ein Eintrag unter „Apps“ |
| Noch offen | Windows-Installation von einer erzeugten ISO bis zum Desktop; Lauf auf x64-Hardware; Darstellung bei Skalierung über 100 % |

## Quellen

- woshub.com: [Add Updates into Windows Image](https://woshub.com/add-updates-into-windows-image/) (Befehlsfolge DISM)
- Microsoft Learn: DISM Image Management / Operating System Package Servicing Command-Line Options
- Microsoft Update Catalog: Aufbau von `Search.aspx` und `DownloadDialog.aspx`, selbst ausgelesen (Stand 09.12.2026)
- aria2 1.37.0: [GitHub-Release](https://github.com/aria2/aria2/releases/tag/release-1.37.0); SHA-256 der ZIP-Datei
  abgeglichen mit [winget-pkgs `aria2.aria2` 1.37.0](https://github.com/microsoft/winget-pkgs/tree/master/manifests/a/aria2/aria2/1.37.0) (abgerufen 09.12.2026)
- Microsoft Learn: [Update Windows installation media with Dynamic Update](https://learn.microsoft.com/en-us/windows/deployment/update/media-dynamic-update)
  (Reihenfolge OS-Updates → Bereinigung → .NET, Umgang mit `0x800F0806`; WinRE, boot.wim, Safe OS und Setup Dynamic
  Update, `0x8007007E`; Stand der Seite 04.08.2026, abgerufen 08.12. und 10.12.2026)
- Microsoft Learn: Checkpoint-Updates im Update Catalog (Stand der Seite 19.11.2026, abgerufen 10.12.2026)
- Microsoft KB5025885 und KB5132953: Secure-Boot-Zertifikate 2011/2023 (abgerufen 10.12.2026)
- Microsoft Update Catalog: Titel der Safe OS und Setup Dynamic Updates (z. B. KB5135568, KB5135609; Stand 12/2026)
- Microsoft PE/COFF-Spezifikation: Datenverzeichnis „Certificate Table“ (Security Directory)
- ECMA-167 3rd Edition (Volume and File Structure), OSTA UDF 1.02
- ECMA-119 (ISO 9660), El Torito Bootable CD-ROM Format Specification 1.0
- Struktur der Original-Microsoft-ISO (Bootkatalog: BIOS 8 Sektoren, UEFI 1 Sektor), selbst ausgelesen
- WiX Toolset: [Dokumentation](https://docs.firegiant.com/wix/) (u. a. `RemoveFolderEx`, `wix msi validate`) und
  Quelltext des Tags `v5.0.2` auf [GitHub](https://github.com/wixtoolset/wix) (Unterbefehl `msi validate`),
  abgerufen 11.12.2026
- Microsoft Learn: `SetNamedSecurityInfoW`, `ConvertStringSecurityDescriptorToSecurityDescriptorW`, Security
  Descriptor String Format, `msiexec`-Befehlszeile und Rückgabewerte (0, 3010)
- Microsoft Learn: [Exclusions in Microsoft Defender Antivirus](https://learn.microsoft.com/en-us/defender-endpoint/microsoft-defender-antivirus-exclusions-overview),
  Abschnitt zu kontextbezogenen Ausnahmen (Syntax `\:{PathType:folder,Process:"…"}`, Plattform ab 4.18.2205.7,
  Unterordner eingeschlossen, keine Anzeige in „Windows-Sicherheit“; Stand der Seite 05.12.2026, abgerufen 18.12.2026)
- Microsoft Defender: `New-MpPerformanceRecording` / `Get-MpPerformanceReport` (Messung der Prüfzeit, eigene Messung 18.12.2026)

## Lizenz und Hinweise

Lizenziert unter der [Apache License 2.0](LICENSE). Nutzung auf eigene Gefahr: Vor dem produktiven Einsatz eine
erzeugte ISO testweise installieren.

Microsoft, Windows und DISM sind Marken der Microsoft Corporation. Dieses Projekt steht in keiner Verbindung zu
Microsoft. Updates und ISOs werden nicht mitgeliefert, sie stammen aus den offiziellen Quellen des Nutzers.

---

Mit Unterstützung von KI erstellt.
