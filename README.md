# Toaster Mic 0.6.0 (Android + Windows, Rust)

WLAN-Mikrofon: das Handy nimmt auf, der PC spielt das Signal in VB-CABLE ab, und jedes Programm nutzt **CABLE Output** als Mikrofon. Beide Apps sind ab 0.5 in Rust geschrieben und auf geringen Akku-, CPU- und Speicherbedarf im Hintergrund ausgelegt. Android 9+, Windows 10/11 x64.

## Download

Jeder Stand von `main` wird automatisch gebaut, getestet und als neuester Release veröffentlicht:

- **Windows-Installer:** [ToasterMic-Setup.exe](https://github.com/Toaster187/Toaster-Mic/releases/latest/download/ToasterMic-Setup.exe) (ohne Administratorrechte, Deinstallation über die Windows-Einstellungen)
- **Android:** [ToasterMic.apk](https://github.com/Toaster187/Toaster-Mic/releases/latest/download/ToasterMic.apk)
- Windows ohne Installer: [ToasterMic-Windows-x64.zip](https://github.com/Toaster187/Toaster-Mic/releases/latest/download/ToasterMic-Windows-x64.zip)

## Starten

- **Windows:** Installer ausführen. VB-CABLE muss installiert sein; **CABLE Input** wird automatisch als Audioziel gewählt.
- **Android:** APK installieren. Neuere Releases installieren sich über ältere. Eine Version 0.4 muss vorher einmal **deinstalliert** werden, weil sie mit einem anderen Schlüssel signiert ist.

1. Handy und PC im selben lokalen Netz.
2. Auf dem Handy **Mikrofon starten**, Mikrofonberechtigung erteilen.
3. Am PC die angezeigte **Handy-IP** eintragen und **Verbinden**.
4. Im Zielprogramm (Discord, OBS, …) **CABLE Output** als Mikrofon wählen.

## Modi

- **Mono:** automatische Android-Eingabe (Rohsignal, wenn das Gerät es anbietet).
- **Stereo:** zwei getrennte Mikrofone. Auf dem Pixel 9 werden die drei Rohkanäle gelesen und die zugeordneten Mikrofone oben und unten übertragen. Davor einmal **Einstellungen → Mikrofone zuordnen** (Ruhe, oben, unten, hinten je drei Sekunden). Auf anderen Geräten genügt die Zuordnung von oben und unten; externe Stereo-Eingänge brauchen keine Zuordnung.
- **Studio:** alle eingebauten Mikrofone (Pixel 9: drei) gehen **unverarbeitet** an den PC. Erst dort werden sie zu einer lauten, klaren Stimme verrechnet, damit der Handy-Akku geschont wird. Die Kette: 80-Hz-Hochpass, Laufzeitausgleich zwischen den Mikrofonen (GCC-PHAT), Gewichtung nach Signal-Rausch-Abstand, Pegelautomatik bis +40 dB, Rauschunterdrückung (RNNoise, *Aus/Mittel/Stark* in den PC-Einstellungen), Kompressor und Limiter bei −1 dBFS. Zusätzliche Verzögerung etwa 22 ms, PC-Last etwa 6 % eines Kerns.

## Live-Schalter (Nicht stören)

Während der Übertragung aktiviert Android die eigene Regel **„Toaster Mic Live“**: Benachrichtigungen, Nachrichten, Erinnerungen, Termine und Systemtöne sowie deren Vibration sind stumm. **Anrufe, Wecker und Medien bleiben erlaubt.** Nach dem Stoppen wird die Regel wieder ausgeschaltet, auch nach einem Absturz beim nächsten Start. Einmalig muss in den App-Einstellungen der Zugriff auf „Nicht stören“ erlaubt werden.

## Always-On

Auf Handy **und** PC gibt es einen Schalter ganz oben auf der Hauptseite (am PC zusätzlich im Menü des Infobereich-Symbols). **Nur wenn beide an sind**, startet das Handy-Mikrofon von selbst:

1. Beim ersten Mal am PC die Handy-IP eintragen und auf beiden Geräten Always-On einschalten. Die Geräte handeln dabei einen Schlüssel aus und koppeln sich. Das Mikrofon bleibt aus.
2. Öffnet am PC ein Programm **CABLE Output** (Discord, OBS, …), weckt der PC das Handy. Vier Sekunden nachdem das letzte Programm das Mikrofon freigegeben hat, stoppt die Aufnahme wieder.
3. Nach Verbindungsabbrüchen, Neustarts, Standby und IP-Wechseln finden sich die Geräte selbst wieder.

- **Anzeige:** Beide Apps zeigen, ob die andere Seite erreichbar ist und ob dort Always-On an ist.
- **Manueller Start:** Nach **Mikrofon starten** (Handy) oder **Verbinden** (PC) ist der Always-On-Schalter dort ausgeblendet. Nach dem Stoppen ist er wieder da, in der vorherigen Stellung.
- **Stoppen während Always-On:** Wer die Aufnahme am Handy oder PC stoppt, während ein Programm sie nutzt, hat Ruhe, bis das Programm das Mikrofon freigegeben hat. Erst das nächste Öffnen startet es wieder.
- **Mehrere PCs:** Ein Handy kann mit beliebig vielen PCs gekoppelt sein. Der erste PC koppelt sich von selbst. Bei jedem weiteren fragt das Handy (Hinweis in der App und als Benachrichtigung), ob du ihn **zulassen** willst. Sobald du am Handy einmal einen PC entfernt hast, fragt es immer, auch bei leerer Liste. Nach **Ablehnen** fragt der PC erst wieder, wenn dort Always-On aus- und eingeschaltet wurde.
- **Gekoppelte PCs:** Der gleichnamige Knopf auf der Hauptseite der Handy-App zeigt alle PCs mit Namen und Zustand. Dort lässt sich jeder PC **umbenennen**, mit **Darf das Mikrofon einschalten** pausieren (er bleibt gekoppelt) oder **entfernen**. Am PC geht das Aufheben weiterhin in den Einstellungen; beides wirkt auf beiden Seiten.
- **Gleichzeitig:** Brauchen mehrere PCs das Mikrofon, bekommt es der PC, bei dem es zuletzt angefordert wurde. Der andere zeigt das an und macht von selbst weiter, sobald der neuere fertig ist.
- **Ruhezustand am Handy:** Der kleine Hintergrundprozess `:audio` (ohne Oberfläche) wartet auf dem UDP-Port. Es gibt keine Aufnahme, keinen Wake-Lock, keinen WLAN-Lock und keine Timer. Der PC meldet sich alle 30 Sekunden mit einem kleinen verschlüsselten Paket.
- **Wecken:** Das Handy sendet sofort nach dem Weckpaket. Die ersten 10 Sekunden laufen im **Schnellstart**: niedrigste Latenz, und im Studio-Modus das beste Einzelmikrofon, während die Studio-Kette im Hintergrund einschwingt.
- **Android-Grenze:** Ab Android 11 darf ein Mikrofondienst nach einem Neustart des Handys, nach einem **App-Update** oder wenn Android den Dienst beendet hat, nicht von selbst wieder aufnehmen. Es erscheint dann die Benachrichtigung **„Toaster Mic bereitstellen“**; ein Tipp oder das Öffnen der App genügt. Akkunutzung für Toaster Mic auf „uneingeschränkt“ stellen.
- Damit der PC nach einem Neustart wieder bereit ist, dort **Mit Windows starten** einschalten. Fragt die Windows-Firewall beim ersten Start, Toaster Mic **zulassen**.
- Handy und PC müssen beide mindestens Version 0.5.2 haben, für mehrere PCs das Handy mindestens 0.6. Ein PC mit 0.5.2 funktioniert mit einem Handy ab 0.6, aber ohne Namen und mit älteren Hinweistexten.

## Latenz und Akku

Einstellung am Handy: **Niedrigste Latenz** (Standard, 5-ms-Pakete, WLAN im Low-Latency-Modus), **Ausgewogen** (10-ms-Bündel) oder **Akku zuerst** (20-ms-Bündel, WLAN darf stromsparen). Gebündelte Pakete werden mit einem einzigen Systemaufruf gesendet. Der PC passt seinen Puffer automatisch an (Vorgaben ab 5 / 15 / 30 / 60 ms, adaptive Reserve, Kürzen in Sprechpausen wie in 0.4).

## Sicherheit

Ephemerer P-256-Schlüsselaustausch, AES-256-GCM für Audio, HMAC-SHA256 für Steuerpakete; die Always-On-Meldungen gekoppelter Geräte sind zusätzlich verschlüsselt (Protokoll v3, [docs/PROTOCOL.md](docs/PROTOCOL.md)). Ohne Kopplung kann sich wie bisher jeder PC im lokalen Netz an ein manuell gestartetes Handy anmelden. Nur im vertrauenswürdigen Netz verwenden. Version 0.4 ist nicht kompatibel.

## Bauen und prüfen

Voraussetzungen: Rust (rustup, `stable-x86_64-pc-windows-gnu`, Targets `aarch64-linux-android` und optional `x86_64-linux-android`), Android SDK mit NDK und Build-Tools, JDK (z. B. aus Android Studio). Visual Studio, Gradle und .NET werden nicht benötigt. `scripts/env.ps1` richtet clang/lld aus dem NDK als Linker ein.

```powershell
./scripts/build.ps1                  # Windows-Paket + Android-APK (arm64), Ergebnis in artifacts/
./scripts/build.ps1 -Target Android -Emulator   # zusätzlich x86_64 für den Emulator
./scripts/test.ps1                   # alle automatischen Prüfungen
```

Aufbau: `crates/toaster-core` (Protokoll, Krypto, Jitter-Puffer, Telefon-Logik, Simulator), `crates/toaster-dsp` (Studio-Kette), `crates/toaster-android-audio` (AAudio, JNI, Einstellungen, Statusdatei), `apps/windows`, `apps/android-engine` (`:audio`-Prozess), `apps/android-ui` (Slint-Oberfläche), `apps/android` (Manifest und die von Android vorgeschriebenen Java-Klassen: Dienst, Activity-Hülle, Nicht-stören-Regel, Boot-Hinweis), `tools/toaster-probe` (Handy-Simulator, PC-Empfänger ohne Audiogerät, Aufnahme-Messung).

`toaster-probe`: `phone` simuliert ein Handy (Mono/Stereo/Studio, Always-On), `pc --host IP` empfängt ohne Audiogerät, `capture` öffnet CABLE Output wie ein Aufnahmeprogramm und misst die Zeit bis zum ersten Ton und Lücken.

Hardware-Abnahme: [docs/DEVICE-TEST.md](docs/DEVICE-TEST.md). Die historischen Treiberquellen unter `driver/` und `setup/` sind nicht Teil des Builds.

## Releases

`.github/workflows/release.yml` baut bei jedem Push auf `main` (Windows-Runner, MSVC, NDK r28c), führt alle Tests aus und veröffentlicht `v<Version>.<Build>` mit Installer, APK und ZIP. Die APK wird mit dem Release-Schlüssel aus den Repository-Secrets `ANDROID_KEYSTORE_BASE64` und `ANDROID_KEYSTORE_PASSWORD` signiert (Alias `toastermic`). Lokale Builds verwenden ihn, wenn `TOASTER_KEYSTORE`, `TOASTER_KEYSTORE_PASSWORD` und `TOASTER_KEY_ALIAS` gesetzt sind, sonst den Debug-Schlüssel. Der Installer entsteht lokal mit `./scripts/build.ps1 -Installer`, wenn Inno Setup 6 installiert ist.
