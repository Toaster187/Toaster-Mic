# Toaster Mic UDP v3

Alle Mehrbyte-Zahlen sind little-endian. Das Handy lauscht standardmäßig auf UDP 8125, ein PC mit Always-On auf UDP 8126. Implementierung: `crates/toaster-core` (`wire.rs`, `keyx.rs`, `phone.rs`); Android und Windows verwenden denselben Code.

## Schlüsselaustausch (`TMK2`, unverändert seit v2)

80 Byte: `TMK2`, Typ (1 = PC, 2 = Handy), drei Nullbytes, 64-Bit-Sitzungs-ID, öffentliche P-256-Koordinaten X und Y (je 32 Byte big-endian). Schlüssel = SHA-256 über die 32-Byte-ECDH-x-Koordinate; derselbe Schlüssel dient für AES-256-GCM und HMAC-SHA256. Das Handy beantwortet identische Angebote identisch, erzeugt höchstens vier neue Schlüsselpaare pro Sekunde und hält einen ausstehenden Austausch 3,5 s. Der PC wiederholt das Angebot jede Sekunde, solange kein Audio eintrifft.

## Datagramm

36 Byte Header, Nutzdaten, 16 Byte Tag. Jedes Datagramm ist höchstens 1472 Byte groß und wird daher nie IP-fragmentiert.

| Offset | Größe | Bedeutung |
| --- | --- | --- |
| 0 | 4 | `TMIC` |
| 4 | 1 | Version `3` |
| 5 | 1 | Typ: HELLO 1, AUDIO 2, STOP 3, PAIR 4, WAKE 5, ANNOUNCE 6, LINK 7 |
| 6 | 1 | Kanäle: Audio 1–4, sonst 0 |
| 7 | 1 | Flags (Audio): Bit 0 stumm, Bit 1 Studio, Bits 2–3 Latenzprofil (0 niedrig, 1 ausgewogen, 2 Akku), Bit 4 reserviert (Wiedergabe-Referenz), Bit 5 Schnellstart |
| 8 | 8 | Sitzungs-ID |
| 16 | 4 | Audio-Sequenz |
| 20 | 4 | `48000` |
| 24 | 2 | Frames: 240 bei 1–2 Kanälen (5 ms), 160 bei 3–4 Kanälen (3,33 ms); Steuerung 0 |
| 26 | 2 | Länge der Steuer-Nutzdaten (≤ 128), Audio 0 |
| 28 | 8 | Zähler (PAIR, WAKE, ANNOUNCE, LINK), sonst 0 |

**Audio:** PCM16 verschachtelt, AES-256-GCM, Nonce = Header-Bytes 8–19, der gesamte Header ist AAD. Die Sequenz wird pro Schlüssel nie wiederverwendet; vor einem Überlauf beendet das Handy die Aufnahme.

**Steuerung:** Tag = erste 16 Byte HMAC-SHA256 über Header und Nutzdaten.

- **HELLO** (PC → Handy, jede Sekunde): bestätigt den Schlüsselbesitz und hält die Verbindung 3,5 s. Eine aktive Verbindung wird nicht von einem anderen Endpunkt übernommen. Im Ruhezustand wird HELLO ignoriert.
- **STOP** (PC → Handy): beendet die Übertragung.
- **PAIR** (PC → Handy, Sitzungsschlüssel): Nutzdaten = 32-Byte-Kopplungsgeheimnis und optional der PC-Name (UTF-8, höchstens 48 Byte), XOR mit dem Schlüsselstrom HMAC(Sitzungsschlüssel, `TMIC-PAIR` ‖ Sitzung ‖ Zähler). Direkt nach TMK2 erlaubt, auch im Ruhezustand und während ein anderer PC verbunden ist; startet nie das Mikrofon. Das Handy antwortet mit PAIR und einem Ergebnisbyte: 0 = gespeichert, 1 = der Benutzer muss am Handy zustimmen, 2 = Always-On ist am Handy aus, 3 = am Handy abgelehnt (gilt für diese Sitzungs-ID). Nur der erste PC wird ohne Rückfrage gespeichert, und nur, solange am Handy noch nie ein PC entfernt wurde. Der PC sendet PAIR einmal mit und einmal ohne Namen, weil 0.5.2 nur die zweite Form kennt.
- **WAKE** (PC → Handy, Kopplungsgeheimnis): Nutzdaten = TMK2-Angebot des PCs mit derselben Sitzungs-ID. Nur angenommen, wenn am Handy Always-On an und nicht „gestoppt“ ist und der PC dort nicht pausiert wurde. Hat ein anderer gekoppelter PC das Mikrofon, übernimmt der neue es, wenn er Bedarf gemeldet hat (LINK mit Bit 2) und nicht selbst verdrängt wurde (Bit 32); eine von Hand aufgebaute Verbindung ohne Kopplung wird nicht verdrängt. Der Zähler muss größer sein als jeder zuvor angenommene. Das Handy antwortet mit TMK2 und sendet sofort Audio. Wiederholungen desselben WAKE (alle 150 ms in den ersten 10 s eines Verbindungsverlusts, danach jede Sekunde) erhalten dieselbe Antwort. Nach 3 s ohne Audio sendet der PC WAKE zusätzlich alle 5 s an 255.255.255.255 und an die /24-Broadcastadresse der letzten Handy-IP; antwortet das Handy mit TMK2 und passender Sitzungs-ID von einer neuen Adresse, übernimmt der PC diese Adresse.
- **LINK** (PC → Handy, Kopplungsgeheimnis): Zustand des PCs. Alle 30 s, sofort bei jeder Änderung, jede Sekunde bis zur Antwort und alle 5 s, wenn Always-On am Handy aus ist oder das Handy länger als eine Minute fehlt (dann auch per Broadcast).
- **ANNOUNCE** (Handy → PC, Kopplungsgeheimnis): Zustand und UDP-Port des Handys. Als Antwort auf LINK mit dessen Sitzungs-ID und Zähler; unaufgefordert mit eigener Sitzungs-ID und steigendem Zähler an die gespeicherte PC-Adresse und 255.255.255.255, jeweils Port 8126, sowie an den Absender des letzten LINK (Start, Ende, Netzwechsel, Stoppen).

LINK und ANNOUNCE tragen 4 Byte Nutzdaten: Bits, Fähigkeiten (Bit 0 des Handys: versteht Namen), UDP-Port. An Handys mit dieser Fähigkeit hängt der PC in LINK seinen Namen an. Die Nutzdaten sind per XOR mit dem Schlüsselstrom HMAC(Kopplungsgeheimnis, `TMIC-LINK` bzw. `TMIC-ANNC` ‖ Sitzung ‖ Zähler) verschlüsselt. Ab dem zweiten 32-Byte-Block folgt der Kennung ein Byte mit der Blocknummer. Bits: 1 = Always-On an, 2 = das Mikrofon wird gebraucht (PC), 4 = vom Benutzer gestoppt (Handy), 8 = Mikrofon läuft (Handy), 16 = Kopplung aufgehoben, 32 = ein anderer PC hat das Mikrofon übernommen (Handy), 64 = dieser PC ist am Handy pausiert. Das Handy hebt „gestoppt“ und „übernommen“ für einen PC auf, sobald von ihm ein LINK ohne Bit 2 eintrifft, und „übernommen“ für alle, sobald das Mikrofon wieder frei ist.

Jede Kopplung hat ein eigenes Geheimnis, eigene Zähler und einen eigenen Zustand. Ein Datagramm gehört zu dem PC, dessen Schlüssel es bestätigt.

Zähler für WAKE, LINK und ANNOUNCE liegen nie unter der aktuellen Unix-Zeit in Millisekunden.

## Grenzen

Der Austausch schützt gegen passives Mitlesen, nicht gegen einen aktiven Angreifer beim ersten, ungekoppelten Verbinden. Steuerpakete ohne Zähler (HELLO/STOP) sind nicht gegen Wiedereinspielen innerhalb einer Sitzung geschützt. Das Protokoll ist für lokale Netze gedacht, nicht für ins Internet weitergeleitete Ports.
