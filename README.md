# Claude Account Swapper

Speichert mehrere Claude-Code-Logins und wechselt die aktive Authentifizierung ohne erneuten Browser-Login.

## Prinzip

Claude Code nutzt unter Linux genau einen aktiven OAuth-Datensatz in `~/.claude/.credentials.json`. `claude-account` sichert diesen Datensatz unter einem Profilnamen und ersetzt ihn beim Wechsel atomar. Vor jedem Wechsel wird der aktuelle Stand zurueckgesichert, damit von Claude rotierte Tokens nicht verloren gehen.

Zum Login gehoeren zwei Dateien: die Tokens in `~/.claude/.credentials.json` und die Kontodaten, die Claude Code getrennt davon in `~/.claude.json` (`oauthAccount`, `userID`) zwischenspeichert. Der Switcher leert diesen Cache bei jedem Wechsel, damit Claude ihn passend zum neuen Token neu laedt. Bleibt er stehen, meldet Claude Code `Login expired · Please run /login`.

- kein eigener OAuth-Flow
- keine Passwoerter oder IMAP-Zugaenge
- keine Proxy- oder API-Manipulation
- Credentials bleiben lokal und werden nie ausgegeben
- offene Claude-Code-Sessions verwenden den global aktiven Login bei ihrer naechsten Anfrage, wie nach `claude auth login`

Diese Sofortwirkung ist die Staerke des Wechsels und zugleich seine einzige echte Gefahr: gemessen an einer laufenden Session liest Claude Code `.credentials.json` bei **jedem** Request neu. Ein verbrauchter Snapshot wuerde deshalb nicht nur den Wechsel scheitern lassen, sondern jede offene Session und jede IDE-Integration im selben Moment in `401 OAuth access token has expired` reissen.

Deshalb wird ein Snapshot, der vor dem Einsetzen erst verlaengert werden muesste, zuerst in einem eigenen Konfigurationsverzeichnis ausprobiert — dort trifft ein Fehlschlag niemanden. Traegt er, wandert der dabei rotierte Stand live und zugleich ins Profil. Traegt er nicht, bricht der Wechsel ab und der aktive Account laeuft unveraendert weiter. Ein Snapshot mit noch gueltigem Access-Token braucht diese Pruefung nicht und wechselt unveraendert sofort; `claude-account switch <name> --no-check` erzwingt den ungeprueften Tausch.

## Installation

Voraussetzungen: Linux, Rust 1.88 oder neuer und die offizielle Claude-Code-CLI.

Empfohlen: Repository laden und den Desktop-Installer starten:

```bash
git clone https://github.com/EarlySalty/Claude-Account-Swapper.git
cd Claude-Account-Swapper
./install.sh
```

Der Installer legt **Claude Account Swapper** auf dem Desktop und im Anwendungsmenü an. Danach reicht ein Doppelklick. Alternativ kann nur die Kommandozeile installiert werden:

```bash
cargo install --git https://github.com/EarlySalty/Claude-Account-Swapper --locked
```

## Einrichtung

1. **Claude Account Swapper** auf dem Desktop doppelklicken.
2. **Aktuellen Account speichern** wählen und beispielsweise `privat` eingeben.
3. **Neuen Account anmelden** wählen, einen Namen eingeben und einmal den offiziellen Browser-Login abschließen.
4. Danach über **Account wechseln** ohne neuen Browser-Login umschalten.

Das Menü sieht so aus:

```text
[1] Account wechseln
[2] Aktuellen Account speichern
[3] Neuen Account anmelden
[4] Status anzeigen
[5] Auslastung aller Accounts
[6] Grenzen eines Accounts
[7] Automatik und Aufgaben
[8] Beenden
```

Hinter **Automatik und Aufgaben** liegen der automatische Wechsel bei vollem Limit, der Fenster-Ping und die Aufgaben, die auf ein freies Fünf-Stunden-Fenster warten:

```text
Auto-Wechsel bei vollem Limit: aus
Fenster-Ping nach dem Reset:   an
Aufgaben in der Warteschlange: 2

[1] Auto-Wechsel umschalten
[2] Fenster-Ping umschalten
[3] Aufgabe anlegen
[4] Sitzung fortsetzen lassen
[5] Aufgaben anzeigen und loeschen
[0] Zurueck
```

Die bisherigen Terminalbefehle bleiben verfügbar:

```bash
claude-account save privat
claude-account login arbeit
claude-account switch privat
claude-account switch arbeit
```

Ohne Argument öffnet `claude-account` dasselbe Hauptmenü wie der Desktop-Starter.

## Befehle

| Befehl | Wirkung |
| --- | --- |
| `claude-account save <name>` | Speichert den aktuell autorisierten Login. |
| `claude-account login <name>` | Startet einmal `claude auth login --claudeai` und speichert den neuen Login. |
| `claude-account switch <name>` | Wechselt atomar zum gespeicherten Account, nachdem der gespeicherte Login geprueft wurde. `--no-check` ueberspringt die Pruefung. Alias: `use`. |
| `claude-account list` | Zeigt alle Profile, den letzten Sicherungsstand und den Token-Ablauf. |
| `claude-account status` | Zeigt den von Claude bestaetigten aktiven Account. |
| `claude-account usage` | Zeigt fuer jedes Profil die Auslastung des Fuenf-Stunden- und des Wochenfensters samt Reset-Zeitpunkt. |
| `claude-account auto` | Wechselt auf den Account mit den meisten freien Kontingenten, bei drohendem Limit oder fehlendem aktiven Abo. `--threshold <prozent>`, Standard 98. `--dry-run` zeigt nur die Entscheidung. |
| `claude-account limit <name>` | Setzt die eigene Grenze eines Accounts: `--five-hour <prozent>`, `--seven-day <prozent>`. `--hard` verbietet das Anbrechen, `--soft` erlaubt es wieder, `--clear` entfernt die Grenzen. |
| `claude-account sync` | Sichert von Claude rotierte Tokens einmalig ins aktive Profil. |
| `claude-account watch` | Macht dasselbe dauerhaft und frischt untaetige Profile auf; laeuft als Hintergrunddienst. `--interval <sekunden>`, Standard 5. `--auto-switch` schaltet den Wechsel bei vollem Limit einmalig ein, solange die Einstellungen den Auto-Wechsel nicht selbst festlegen (`--auto-switch-threshold <prozent>` setzt dabei die Schwelle); danach gelten allein die Einstellungen. |
| `claude-account keepalive` | Benutzt untaetige Profile, damit ihr Login nicht abläuft. `--max-age-days <tage>`, Standard 7. |
| `claude-account config` | Zeigt die Einstellungen der Automatik. Aendern: `--auto-switch on\|off`, `--ping on\|off`, `--ping-prompt <text>`, `--ping-model <name>`, `--threshold <prozent>`. |
| `claude-account ping` | Sendet eine kurze Nachricht, um ein noch ungenutztes Fünf-Stunden-Fenster zu öffnen. Solange die Bestätigung eines früheren Pings aussteht, wird kein weiterer gesendet. Diese Sperre endet spätestens nach fünf Stunden. |
| `claude-account jobs` | Zeigt die Aufgaben, die auf ein freies Fenster warten. |
| `claude-account job add "<auftrag>"` | Legt einen Auftrag an. `--cwd <pfad>` (Standard: aktuelles Verzeichnis), `--repeat` fuer jedes neue Fenster, `--model`, `--settings`, `--allow-permissions`. |
| `claude-account job resume <sitzungs-id>` | Setzt eine fruehere Sitzung fort, sobald wieder Kontingent da ist. `--prompt <text>`, `--cwd <pfad>`. |
| `claude-account job sessions` | Zeigt die zuletzt benutzten Claude-Sitzungen samt ID und Arbeitsverzeichnis. |
| `claude-account job run\|remove\|enable\|disable <id>` | Fuehrt eine Aufgabe sofort aus, loescht sie oder schaltet sie um. |
| `claude-account` | Öffnet das vollständige Hauptmenü. |

Profilnamen duerfen Buchstaben, Zahlen, `.`, `-` und `_` enthalten.

## Warum Accounts ohne Hintergrunddienst „ablaufen"

Die vollständige Analyse mit allen gemessenen Details steht in [`docs/lebensdauer.html`](docs/lebensdauer.html) — inklusive Token-Lebensdauern, Verhalten bei gescheitertem Refresh und dem Zusammenspiel mehrerer paralleler Sessions. Kurzfassung:

Claude Code verlaengert seinen Login selbststaendig und tauscht dabei den Refresh-Token gegen einen neuen aus. Der alte ist danach verbraucht. Der Switcher hat den Profil-Snapshot frueher nur bei `save`, `switch` und `login` geschrieben — jede Verlaengerung dazwischen fehlte im Profil. Beim naechsten Wechsel zurueck landete der verbrauchte Token wieder in `~/.claude/.credentials.json`, und Claude Code meldete `Login expired · Please run /login`. Der Wechsel selbst funktionierte dabei die ganze Zeit; kaputt war der gespeicherte Stand.

Der Dienst `claude-account watch` schliesst diese Luecke: er beobachtet die aktive Credential-Datei und schreibt jede Verlaengerung sofort in das Profil, zu dem sie gehoert.

### Einrichten

`./install.sh` richtet den Dienst mit ein und startet ihn. Manuell:

```bash
mkdir -p ~/.config/systemd/user
sed "s|__BINARY__|$HOME/.cargo/bin/claude-account|" \
  systemd/claude-account-sync.service >~/.config/systemd/user/claude-account-sync.service
systemctl --user daemon-reload
systemctl --user enable --now claude-account-sync.service
```

### Pruefen

```bash
systemctl --user status claude-account-sync.service
journalctl --user -u claude-account-sync.service -n 20
claude-account list
```

Das Journal enthaelt eine Zeile pro Entscheidung, auch fuer die folgenlosen:

```text
[2026-07-30 11:02:14] Beobachte /home/du/.claude/.credentials.json alle 5s
[2026-07-30 11:02:14] Bereits aktuell: privat
[2026-07-30 18:41:53] Aktualisiert: privat (du@example.com)
[2026-07-30 18:42:03] Uebersprungen: Switcher wird gerade benutzt
```

Eine Ablehnung wird ebenso protokolliert wie ein Erfolg. Meldet der Dienst dauerhaft `ist nicht gespeichert` oder `passt zu mehreren Profilen`, gehoert der aktive Login zu keinem eindeutigen Profil — dann einmal `claude-account save <name>` ausfuehren.

### Untaetige Profile am Leben halten

Ein Snapshot kann perfekt gepflegt und trotzdem wertlos sein: der Refresh-Token laeuft rund 30 Tage nach seiner letzten Nutzung ab. Dagegen hilft nur, das Profil zu benutzen.

Der Dienst frischt darum alle zwoelf Stunden jedes Profil auf, das laenger als sieben Tage nicht gesichert wurde. Es bekommt einen minimalen Request in einem eigenen `CLAUDE_CONFIG_DIR` — der aktiv eingeloggte Account bleibt unberuehrt, und vor dem Schreiben wird geprueft, dass er sich nicht veraendert hat.

```text
[2026-07-30 11:12:53] Untaetige Profile werden nach 7 Tagen aufgefrischt
[2026-07-30 11:12:53] Auffrischung uebersprungen: privat ist aktiv
[2026-07-30 11:12:55] Aufgefrischt: arbeit (du@example.com)
[2026-07-30 11:12:57] Abgelaufen: alt (alt@example.com) braucht einen neuen Login
```

Manuell: `claude-account keepalive`. Abschalten: `watch --no-keepalive`. Ein bereits abgelaufenes Profil wird nicht angefasst, sondern nur gemeldet — retten kann es dann nur noch `claude-account login <name>`.

### Bei vollem Limit selbst wechseln

Kennt T3 denselben Login samt Organisation, nimmt der Switcher die von T3 gemessenen Zahlen (hoechstens zehn Minuten alt) und fragt die Auslastungs-API nur sonst. Der gespeicherte Login wird davor wie bisher geprueft und bei ruhenden Accounts erneuert. Hat ein Account keine Messung aus den letzten 30 Minuten, melden das `claude-account limit-compact`, das Webpanel und einmal das Journal.

Anthropic meldet die Auslastung zum Login, nicht zum Geraet. Damit laesst sich auch die Auslastung eines Accounts lesen, der gerade nicht aktiv ist — und genau das macht einen Wechsel moeglich, bevor die Arbeit steht. Die Abfrage verbraucht selbst kein Kontingent.

Der automatische Wechsel ist **standardmaessig aus**: er greift in laufende Sitzungen ein, und das gehoert eingeschaltet, nicht vorausgesetzt. Eingeschaltet wird er in den Einstellungen: `claude-account config --auto-switch on`, im Menue oder im Webpanel. Der Dienst liest die Einstellungen bei jeder Pruefung neu, ein Neustart ist nicht noetig. `watch --auto-switch` schaltet ihn nur ein, solange die Einstellungen den Auto-Wechsel nicht selbst festlegen; danach gilt allein die Datei. Auch bei ausgeschaltetem Wechsel laedt der Dienst jede Minute die Auslastung aller Accounts. Das haelt die Anzeige samt Reset-Zeiten aktuell und frischt dabei den Login untaetiger Accounts auf, bevor sein Access-Token ablaeuft; ein spaeterer Wechsel muss ihn dann nicht erst pruefen und geht sofort. Mit `watch --no-keepalive` unterbleibt diese Auffrischung: die Auslastung wird dann nur mit noch gueltigem Access-Token geladen.

Ist er eingeschaltet, prueft der Dienst jede Minute. Erreicht das Fuenf-Stunden-Fenster des aktiven Accounts 98 Prozent, wechselt er auf den Account mit der niedrigsten Auslastung. Ein Account, dessen Wochenlimit voll ist, faellt dabei aus, auch wenn sein kurzes Fenster leer ist. Ist kein Account frei, gewinnt der mit dem fruehesten Reset — wobei ein Account erst dann als frei gilt, wenn *alle* seine vollen Fenster zurueckgesetzt sind.

```text
[2026-08-03 18:38:35] Auslastung privat: 5h 96%, 7d 37%
[2026-08-03 18:38:35] Auslastung arbeit: 5h 100%, 7d 76%
[2026-08-03 18:38:35] Wuerde wechseln zu arbeit: alle Accounts sind voll; `privat` (5h 96%, 7d 37%, Schwelle 90%) wartet laenger als `arbeit` (5h 100%, 7d 76%, Schwelle 90%, frei ab 2026-08-03 21:39)
```

Ein Account, dessen Auslastung sich nicht abrufen laesst, wird als Ziel ausgeschlossen und mit Grund gemeldet: ein Wechsel auf gut Glueck kann im naechsten vollen Limit landen. Einzige Ausnahme ist ein ruhender Account, den die API drosselt: er zaehlt mit seinem letzten Stand, wenn kein Account mit frischen Zahlen frei ist. Schwelle aendern: `claude-account config --threshold 95`. Wieder abschalten: `claude-account config --auto-switch off`. Einzeln pruefen: `claude-account usage`, `claude-account auto --dry-run`.

Die Reserve kann einen Wechsel vor der Schwelle auslösen: Bei 98 Prozent Grenze und 5 Prozentpunkten Reserve wird ab 93 Prozent ein sicheres Ziel gesucht, auch ohne Verlauf. Steigt der Verbrauch schnell, kann die Prognose früher wechseln. Die dreistündige Mindestverweildauer gilt nur für den Wochenausgleich. Der Schutz vor einem vollen Limit greift auch unmittelbar nach einem automatischen Wechsel. Manuelle Fixierungen gelten, solange ein aktives Abo bestätigt ist.

#### Wochenkontingent gleichmaessig verbrauchen

Standardmäßig an (`weekly_pacing` in der Konfiguration, im Webmenü unter Automatik). Der Dienst berechnet für jeden Account, wie viel Wochenkontingent pro Stunde bis zum Reset verbraucht werden müsste. Er bevorzugt den höheren Bedarf. Ein vorausschauender Wochenausgleich setzt mindestens 15 Prozent mehr Bedarf als beim aktiven Account, mindestens zehn Prozentpunkte Platz im Fünf-Stunden-Fenster und drei Stunden seit dem letzten Wechsel voraus. Das Ziel muss außerdem in beiden Fenstern unter seiner Grenze abzüglich der doppelten Sicherheitsreserve liegen. Bei der Standardreserve von fünf Prozentpunkten sind das zehn Punkte Abstand. Der Schutz vor einem vollen Limit greift unabhängig von der dreistündigen Wartezeit. Der Wochenausgleich verwendet die vorhandenen Messungen und löst keine zusätzlichen Abfragen aus.

#### Eigene Grenzen pro Account

Die globale Schwelle sagt „bis hierhin darf jeder Account". Soll ein einzelner Account frueher in Ruhe gelassen werden — etwa weil sein Wochenkontingent fuer etwas anderes freibleiben soll — bekommt er eine eigene Grenze:

```bash
claude-account limit arbeit --five-hour 80 --seven-day 50
claude-account limit reserve --seven-day 20 --hard
claude-account limit arbeit --clear
```

Beide Angaben sind unabhaengig; was nicht gesetzt ist, faellt auf die globale Schwelle zurueck. Eine Grenze wirkt in beide Richtungen: der Account wird bei Erreichen verlassen **und** nicht mehr als Ziel gewaehlt. Ohne diese zweite Haelfte waere die Reserve wertlos — der naechste Wechsel wuerde sie sofort wieder anbrechen.

Genau daraus folgt der Notfall: waeren alle Accounts ueber ihren eigenen Grenzen, gaebe es kein Ziel mehr, obwohl ueberall noch Kontingent liegt. Deshalb laeuft die Auswahl in drei Stufen.

1. Ein Account unter seiner eigenen Grenze — der freieste gewinnt.
2. Gibt es keinen: ein Account mit echtem Restkontingent. Seine Reserve wird angebrochen, und das steht so im Protokoll.
3. Gibt es auch den nicht: der Account, der am fruehesten wieder frei wird.

`--hard` nimmt einen Account aus Stufe 2 heraus: seine Grenze wird nie angebrochen, dann wird lieber gewartet. Erneutes `claude-account save` sichert nur Tokens und laesst die Grenzen stehen. `claude-account list` und `claude-account usage` zeigen sie mit an.

#### Wenn die Auslastungs-Abfrage selbst blockiert

Der Endpunkt ist ratenbegrenzt und antwortet unter Last mit `429`. Ohne Gegenmassnahme faellt dann ausgerechnet der Account als Ziel aus, der bewertet werden muesste. Deshalb zwei Vorkehrungen:

- Der aktive Account wird frühestens alle drei Minuten abgefragt, ruhende Accounts alle zehn Minuten. Alle Verbraucher teilen eine persistierte Pause bei HTTP 429. Nach einem Reset wird eine neue Messung versucht, sobald die gemeinsame Pause es erlaubt.
- Jede gelesene Auslastung wird gemerkt. Ein Stand innerhalb dieser Abstaende wird ohne neue Anfrage benutzt; scheitert eine Anfrage, traegt ein Stand bis zu 30 Minuten weiter. Sein Alter steht dann in jeder Zeile, die darauf beruht. Aeltere Zahlen gelten nur noch fuer einen ruhenden Account, den die API drosselt, und nur wenn kein Account mit frischen Zahlen frei ist. Fenster, deren Reset vorbei ist, zaehlen dabei als leer.

Gemerkt werden nur Prozentwerte und Zeitpunkte, keine Zugangsdaten.

#### Vor der Limit-Pause kompaktieren

Sind alle Accounts voll, haelt die Limit-Pause laufende Threads an. Kurz davor kompaktiert sie warme, ruhende T3-Threads, damit sie nach der Pause billig weiterlaufen. Das beginnt, sobald einer von zwei Ausloesern greift:

- jeder Account steht bei `--compact-from` Prozent (Standard 85) oder ist schon voll, und keiner wird in der naechsten Stunde frei;
- die Prognose sieht die Pause in hoechstens `--compact-lead-minutes` Minuten (Standard 30, `0` schaltet sie ab). Sie rechnet den Verbrauch aller Accounts der letzten 20 Minuten gegen den Rest bis zur Pausenschwelle und zaehlt Resets mit, die vorher faellig sind.

`claude-account limit-compact` zeigt Einstellungen, Prognose und Zustand.

#### Nach einem Subagent kompaktieren

Mit `claude-account limit-compact --after-subagent on` merkt sich der Hook, wenn eine T3-Sitzung mit Claude-Modell einen Subagent im Hintergrund startet (`Agent` oder `Task` ohne `run_in_background: false`, `spawn_subagent`, `delegate_task` auch mit MCP-Praefix, nicht im Modus `sync`). Sobald dieser Thread danach ruht (Ruhezeit wie oben) und noch im Cache-Fenster liegt, schickt der Hintergrunddienst ein `/compact`, falls der Kontext mindestens `--min-context-tokens` hat. Standard ist aus; `--scope-session` grenzt es wie die Limit-Pause ein, und waehrend einer Limit-Pause werden offene Vormerkungen verworfen.

#### Nach langer Ruhe kompaktieren

Mit `claude-account limit-compact --idle-compact-minutes 30` kompaktiert der Hintergrunddienst jeden offenen T3-Thread mit Claude-Modell, der seit mindestens 30 Minuten ruht, solange er noch im Cache-Fenster liegt (Standard 55 Minuten) und mindestens `--min-context-tokens` im Kontext hat. Erledigte (settled), laufende und Threads mit wartender Nachricht bleiben unberuehrt. Je Minute sind es hoechstens `max_compactions` Threads. Ein geprueft zu kleiner Thread wird erst wieder angesehen, wenn er erneut gelaufen ist. `0` schaltet es ab (Standard), der Wert muss unter dem Cache-Fenster liegen; `--scope-session` grenzt es ein, waehrend einer Limit-Pause ruht es.

### Weiterlaufen auf einem anderen T3-Account

Hat T3 mehrere Claude-Instanzen mit verschiedenen Logins (Einstellungen → Provider, je Instanz ein eigenes `homePath`), scheitert ein Thread bei vollem Limit seines Accounts mitten in der Aufgabe. T3 selbst parkt ihn dann bis zum Reset oder wartet auf den Wechsel von Hand. Mit `claude-account limit-compact --failover on` setzt der Hintergrunddienst so einen Thread sofort auf der Instanz mit dem freiesten anderen Login fort. Er schickt dieselbe Nachricht wie der Modellwaehler von T3 (`message.dispatch` mit anderer `modelSelection`, fortgesetzt vom gescheiterten Lauf); die Uebergabe plant T3 selbst.

- Gemessen wird mit dem, was T3 je Instanz veroeffentlicht (Fuenf-Stunden- und Wochenfenster sowie das Wochenfenster des Modells, das der Thread nutzt, ab `--threshold`, Standard 97 %; ein volles Fenster eines anderen Modells sperrt nicht), nicht mit den Tokens des Swappers. So geraten sich der Login in einem eigenen `homePath` und die Profile des Swappers nicht ins Gehege.
- Instanzen mit demselben Login (gleiche E-Mail und Workspace) teilen ein Kontingent; zwischen ihnen wird nie gewechselt. Bleibt die eigene Instanz nach dem Scheitern frei gemeldet (der Swapper hat den Login getauscht oder das Fenster ist zurueck), laeuft der Thread dort weiter.
- Nur Threads, die nichts Offenes erwarten und nicht erledigt sind. In den ersten `--failover-window-minutes` (Standard 30) nach dem Scheitern gilt das für jeden Thread, danach nur für eigenständige, solange ihr Limit noch nicht zurückgesetzt ist: Wird bis dahin irgendein Account frei, laufen sie dort weiter. Um den eigenen Reset kümmert sich T3 selbst, Unterthreads ersetzt der Elternthread. Ein von T3 geparkter Thread zählt auch dann, wenn nach dem Limit noch ein Hintergrundbefehl endete und der letzte Lauf deshalb als abgeschlossen gilt. Jeder Durchlauf setzt alle wartenden Threads fort, für die ein Account frei ist. Sind mehrere Logins frei, verteilen sie sich: Jeder in diesem Durchlauf schon vergebene Thread zählt bei der Wahl wie 5 Prozentpunkte zusätzliche Auslastung. Ob ein Account frei ist, entscheidet allein seine gemessene Auslastung. Ein Thread wird auf einer Instanz, von der aus er schon fortgesetzt wurde, erst wieder fortgesetzt, wenn ihr Limit seitdem zurückgesetzt und danach neu gemessen wurde, spätestens nach sechs Stunden. Hoechstens drei Versuche je Thread in sechs Stunden, auch ueber neue Laeufe hinweg. Ist `--scope-session` gesetzt, wirkt der Failover nur auf Threads mit einer der gelisteten Sitzungen.
- Solange ein Thread am Limit steht, lässt der Dienst T3 höchstens alle fünf Minuten die Kontingente neu messen. T3 tut das sonst nur, wenn jemand die Auslastung öffnet.
- Standard ist aus. Jede Fortsetzung steht im Journal (`T3-Failover: ...`), Fehler stehen ebenfalls dort. Wartet ein Thread, weil kein Account frei ist, die Versuche verbraucht sind oder T3 nach einer Fortsetzung keinen Lauf begonnen hat, steht das einmal mit Grund und Reset im Journal und laufend in der Ausgabe von `claude-account limit-compact`.


### Mehrere Claude-Instanzen in T3

Limit-Pause, Kompaktieren und Fortsetzen gelten für jede Claude-Instanz, die in den T3-Einstellungen steht. Instanzen ohne eigenes `homePath` nutzen wie bisher `~/.claude` und den Account-Pool. Jeder weitere Ordner hat einen eigenen Login:

- Beurteilt wird nur dieser Account, mit den Zahlen aus T3 oder aus dem gespeicherten Profil desselben Logins. Pause und Merker liegen getrennt je Ordner (`limit-compact-<ordner>.json`). Gibt es keine frischen Zahlen, wird nicht pausiert und nichts geschickt.
- Dort wechselt nie automatisch der Account, und es gibt keinen Fenster-Ping.
- Sitzungen, die nicht aus T3 kommen, hält die Limit-Pause in diesen Ordnern nicht an.
- Der Dienst verlinkt `settings.json`, `CLAUDE.md`, `agents`, `commands`, `output-styles` und eigene Skills aus `~/.claude` dorthin. Vorhandene eigene Dateien bleiben stehen und werden im Journal genannt.
- Setzt T3 einen Thread beim Reset selbst fort, wartet der Switcher und schickt keine zweite Fortsetzung.
- `claude-account limit-compact` zeigt jede weitere Instanz mit Auslastung, Prognose, pausierten Sitzungen und Kompaktierungen oder nennt die fehlende Messung.
- T3 wird für diese Ordner nur gefragt, wenn Limit-Pause, Kompaktieren nach einem Subagent oder Kompaktieren bei Leerlauf eingeschaltet ist. Verlinkt wird immer.

Ein Konfigurationsordner, der weder `~/.claude` ist noch in T3 steht (etwa ein eigenes `CLAUDE_CONFIG_DIR` im Terminal), bekommt keine Limit-Pause, und der Switcher merkt sich für ihn nichts.

### Das Fenster von selbst eroeffnen

Das Fuenf-Stunden-Fenster beginnt nicht mit dem Reset, sondern mit der ersten Anfrage danach. Wer erst Stunden spaeter wieder etwas tippt, verschiebt seine ganzen fuenf Stunden nach hinten. Der Fenster-Ping nimmt das ab:

```bash
claude-account config --ping on
```

Meldet die Auslastungs-Abfrage kein laufendes Fenster mehr — die Schnittstelle liefert dann `resets_at: null` bei 0 Prozent —, schickt der Dienst `Bist du da?` mit dem kleinsten Modell los und eroeffnet es damit. Solange ein Fenster laeuft, tut er nichts: hineinzufunken wuerde nur Kontingent kosten und nichts bewirken. Die Bestätigung darf nur auf einer späteren zulässigen API-Messung beruhen. Ein gespeicherter Stand von vor dem Ping bestätigt kein neues Fenster. Der naechste Versuch folgt fruehestens 15 Minuten spaeter.

Text und Modell sind aenderbar: `--ping-prompt`, `--ping-model`.

### Aufgaben, die auf ein freies Fenster warten

Statt nur ein Fenster zu eroeffnen, kann der Dienst damit auch gleich arbeiten:

```bash
claude-account job add "Räum die offenen TODOs im Repo auf" --cwd ~/Documents/projekt
claude-account job add "Kurzer Statusbericht" --repeat
claude-account job resume 3f2a1b90-... --prompt "Mach da weiter, wo du aufgehoert hast."
```

Eine Fortsetzung laeuft mit `--allow-account-switch`, also auch mit dem inzwischen aktiven Login. Gibt es die Sitzung nicht mehr, wird die Aufgabe abgeschaltet.

Eine Aufgabe laeuft als `claude -p` im angegebenen Verzeichnis, ohne Rueckfragen (`--allow-permissions` schaltet das ab), und wartet auf ein freies Fuenf-Stunden-Fenster. Eine haengende Aufgabe wird spaetestens nach fuenf Stunden beendet. Ihre komplette Ausgabe steht in `~/.claude-account-switcher/jobs/<id>.log`, das Ergebnis in der Aufgabe selbst.

Für Aufgaben gelten folgende Regeln:

- Beide Fenster muessen unter der Schwelle liegen.
- Das Fünf-Stunden-Fenster muss ein anderes sein als beim letzten Lauf. Beim Anlegen merkt sich die Aufgabe das gerade laufende Fenster und startet im nächsten. Läuft gerade keines, startet sie sofort.
- Zwischen zwei Läufen liegen mindestens 15 Minuten. Wenn das Konto beim Lauf zugeordnet werden konnte, wartet die Aufgabe zusätzlich auf eine spätere gültige Messung desselben Kontos. Jede solche Messung beendet die zusätzliche Sperre, auch bei einem ungenutzten oder später eröffneten Fenster. Nur ein Reset, der zum ursprünglichen Fünf-Stunden-Fenster passen kann, wird dem alten Lauf zugerechnet. Ohne spätere Messung endet die Sperre spätestens nach fünf Stunden. War die Kontozuordnung beim Lauf unbekannt, gilt nur der Abstand von 15 Minuten.
- Meldet die Auslastungs-API für ein aktives bezahltes Abo kein Fünf-Stunden-Fenster, tritt das Wochenfenster an seine Stelle: eine wiederholte Aufgabe läuft einmal je Wochenfenster, und der Ping sendet nichts. Bei Free und bei einem nicht bestätigten Abo gilt ein fehlendes Fünf-Stunden-Fenster als Messfehler.

Es laeuft immer nur eine Aufgabe gleichzeitig, und zwar in einem eigenen Faden — der Dienst sichert waehrenddessen weiter rotierte Tokens. Eine einmalige Aufgabe ist nach einem **erfolgreichen** Lauf erledigt; scheitert sie, bleibt sie mit der Begruendung stehen. Fehlt ihr Arbeitsverzeichnis, wird sie abgeschaltet statt blind gestartet.

Jede Entscheidung steht im Protokoll — auch jedes Warten, mit Grund. Wiederholt wird eine Wartebegruendung erst, wenn sie sich aendert.

### Was der Dienst nicht tut

Er schreibt niemals in ein Profil, dessen Zuordnung unklar ist. Widersprechen sich Claudes Identitaets-Cache und der zuletzt vom Switcher gesetzte Account, bleibt alles unveraendert und der Grund steht im Journal. Lieber ein nicht gesicherter Stand als fremde Tokens im falschen Profil.

Kennt Claude die Kontodaten noch nicht — der Zustand direkt nach einem Wechsel — wartet der Dienst, statt auf den Switcher-Status zurueckzufallen. Genau in diesem Fenster koennte eine parallel laufende Session die Datei geschrieben haben. Sobald Claude Code einmal gelaufen ist, wird der aktuelle Stand gesichert; verloren geht dabei nichts, es dauert nur laenger. Der manuelle Befehl `claude-account sync` nutzt den Switcher-Status weiterhin als Rueckfallebene, weil dort ein Mensch weiss, was er gerade gewechselt hat.

Ausschalten: `systemctl --user disable --now claude-account-sync.service`. Ohne den Dienst bleibt der manuelle Weg `claude-account sync` nach jeder laengeren Sitzung.

## Verteiler (Account-Auswahl, Schattenmodus)

`claude-account distributor --socket <pfad> --config <pfad>` lässt T3 alle fünf Minuten die Kontingente seiner Accounts neu abrufen, liest sie und beantwortet über einen Unix-Socket, welches Modell auf welchem Account als Nächstes liefe. Er läuft nur im Schattenmodus: Er startet nichts und ändert am Wechsel bei vollem Limit nichts.

Die Unit `systemd/claude-account-distributor.service` wird nicht von `install.sh` eingerichtet. Zum Einrichten `__BINARY__` durch den Pfad zu `claude-account` ersetzen, die Datei nach `~/.config/systemd/user/` legen und mit `systemctl --user enable --now claude-account-distributor.service` starten. Die Unit erwartet die Konfiguration unter `~/.claude-account-distributor/config.json`. Die Datei enthält die Datenbank-URL, also auf Modus `0600` setzen.

```json
{
  "databaseUrl": "postgres://verteiler:PASSWORT@127.0.0.1:5432/verteiler",
  "pyramidPath": "~/pyramide.json",
  "modelAliases": { "kurz": "claude-example-1" },
  "harnessPrefixes": ["gpt-example-"],
  "quotaSources": [{ "url": "http://127.0.0.1:8080/quota" }],
  "pollSeconds": 300
}
```

| Feld | Pflicht | Standard | Bedeutung |
|---|---|---|---|
| `databaseUrl` | ja | | Postgres-URL, Verbindung ohne TLS. Der Dienst legt das Schema `verteiler` selbst an und braucht dafür `CREATE` auf der Datenbank. |
| `pyramidPath` | ja | | JSON-Datei mit den Rollen und ihren Modellen, wird bei jeder Auswahl neu gelesen. |
| `t3Url` | nein | `http://127.0.0.1:3773` | Adresse des T3-Servers. |
| `t3Bin` | nein | `~/.local/bin/t3` | T3-Programm. |
| `effortDefaultsPath` | nein | keiner | JSON-Objekt Modell zu Effort, gilt, wenn die Rollendatei keinen nennt. Sonst `high`. |
| `modelAliases` | nein | `{}` | Kurzname zu vollem Modellnamen, wie ihn die Rollendatei verwenden darf, auch als Schlüssel bei Effort und Anbieter. Ohne Eintrag bleibt ein Kurzname unbekannt und wird als nicht verfügbar geführt, auch ohne passendes Konto (`instanceId` ist dann `null`). |
| `harnessPrefixes` | nein | `[]` | Namensanfänge von GPT-Modellen, die im Claude-Harness auf der Instanz `claudeAgent` laufen. |
| `quotaSources` | nein | `[]` | Zusätzliche Quellen für Anbieter ohne Limits in T3, je `url` mit der vollen Adresse des `GET /quota`. |
| `pollSeconds` | nein | `300` | Abstand der Abfragen in Sekunden. |
| `statePath` | nein | `settings.json` neben dem Socket | Zwischenspeicher der Account-Einstellungen. |

`~/` wird in `pyramidPath`, `t3Bin`, `effortDefaultsPath` und `statePath` aufgelöst. Unbekannte Felder und leere Einträge in `modelAliases` oder `harnessPrefixes` beenden den Start mit einem Fehler.

**Ohne `harnessPrefixes`** kennt der Verteiler keine Harness-Modelle. Er ordnet sie dann den Codex-Accounts zu, solange die Rollendatei keinen anderen Anbieter als Claude festlegt, und nennt als Instanz den Codex-Account statt `claudeAgent`; gibt es keinen Codex-Account, findet er für das Modell keinen Account. Das Claude-Kontingent wird dadurch nicht belastet, die Antwort passt aber nicht dazu, wie das Modell tatsächlich gestartet wird. Der Dienst schreibt beim Start eine Zeile ins Protokoll, wenn die Liste leer ist.

## Sicherheit

Die Profile liegen standardmaessig unter `~/.claude-account-switcher/accounts/`. Verzeichnisse erhalten Modus `0700`, Credential- und Statusdateien Modus `0600`. Schreibvorgaenge erfolgen ueber eine temporaere Datei mit `fsync` und atomarem Rename; parallele Switcher-Aufrufe werden per Dateilock serialisiert. Wer die Sperre nach 20 Sekunden nicht bekommt (`CLAUDE_ACCOUNT_SWITCHER_LOCK_WAIT_MS`), bricht mit „Der Account-Switcher ist gerade belegt“ ab, statt still zu warten. Dasselbe gilt für die Sperre einer laufenden Login-Erneuerung: ein Wechsel oder eine zweite Erneuerung desselben Accounts wartet höchstens diese Zeit darauf. Nur die Sicherung eines schon erneuerten Logins wartet, bis die Sperre frei ist.

Ein unbekannter aktiver Login wird niemals still ueberschrieben. Der Switcher verlangt zuerst `claude-account save <name>`. Auch ungueltige Ziel-Credentials und fehlgeschlagene Logins veraendern den vorherigen Login nicht.

`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` und `CLAUDE_CODE_OAUTH_TOKEN` haben bei Claude Vorrang vor der Credential-Datei. Solange eine dieser Variablen gesetzt ist, verweigert der Switcher den Wechsel statt einen falschen Erfolg zu melden.

Credential-Backups sind aktive OAuth-Geheimnisse. Nicht in Git, Cloud-Sync oder unverschluesselte Backups aufnehmen.

## Grenzen

- Aktuell ist das Tool bewusst Linux-only. macOS speichert Claude-Credentials im Keychain und braucht einen anderen Backend-Adapter.
- Am sichersten wird zwischen zwei Prompts gewechselt, nicht waehrend eine Anfrage laeuft.
- Eine laufende Claude-Code-Session haelt `~/.claude.json` im Speicher und schreibt sie beim Beenden komplett zurueck, samt altem Identitaets-Cache. Fuer einen sauberen Wechsel vorher alle offenen Sessions beenden.
- Mit laufendem `claude-account-sync` folgt der gespeicherte Stand den Verlaengerungen von Claude. Ohne den Dienst veraltet er zwischen zwei Wechseln, und ein Rueckwechsel kann `Login expired` melden.
- Der Refresh-Token selbst hat ein Ablaufdatum von etwa 30 Tagen ab der letzten Nutzung. Mit laufendem Dienst wird das durch die Auffrischung abgefangen; ohne ihn braucht ein laenger untaetiges Profil einen neuen Browser-Login. `claude-account list` warnt eine Woche vorher.
- Ein Profil, dessen Token bereits verbraucht ist, laesst sich nicht mehr retten — auch nicht durch die Auffrischung. Der Switcher meldet das, statt es zu verschleiern.
- `claude-account login <name>` macht den neuen Account global aktiv und zieht alle laufenden Sessions mit. Danach gegebenenfalls zurueckwechseln.
- Der Switcher kann keine internen OAuth-Fehler beheben und kein Refresh-Race mehrerer gleichzeitig laufender Claude-Prozesse aufloesen. Schreiben zwei Sessions mit verschiedenen Accounts abwechselnd in dieselbe Credential-Datei, lehnt der Dienst die Zuordnung ab, statt zu raten.

Die ausfuehrliche Anleitung liegt in [`docs/index.html`](docs/index.html).

## Entwicklung

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

Inoffizielles Community-Tool, nicht von Anthropic herausgegeben oder unterstuetzt.
