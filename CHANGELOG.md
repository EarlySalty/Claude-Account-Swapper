# Changelog

## #19: Am Limit wartende Threads laufen alle sofort weiter

Standen mehrere Threads gleichzeitig am Limit und war nur ein anderer Login frei, lief je Minute nur ein Thread weiter. Die übrigen blieben bis dahin unsichtbar geparkt, weder im Journal noch in `claude-account limit-compact`. Jetzt setzt ein Durchlauf alle fort, für die ein Account frei ist. Sind mehrere Logins frei, werden die Threads auf sie verteilt. Wer keinen freien Account findet, steht immer als wartend mit Grund da.

## #18: Limit-Pause und Hooks gelten für jede Claude-Instanz in T3

Bisher galt die Automatik nur für die erste Claude-Instanz. Threads einer zweiten Instanz mit eigenem `homePath` wurden weder kompaktiert noch fortgesetzt, und in ihrem Ordner lief gar kein Hook. Jetzt wird jede Claude-Instanz aus den T3-Einstellungen betreut und nach dem Account beurteilt, mit dem sie angemeldet ist. Ein Account am Limit hält keine Sitzungen eines anderen mehr an.

Der Hintergrunddienst verlinkt außerdem `settings.json`, `CLAUDE.md`, Agents, Befehle, Ausgabestile und eigene Skills in jeden weiteren Ordner. Eine dort vorhandene eigene Datei bleibt stehen und wird im Journal genannt.

`claude-account limit-compact` zeigt jede weitere Instanz mit ihrem Stand. Ein Konfigurationsordner, der weder `~/.claude` ist noch in T3 steht, bekommt keine Limit-Pause mehr.

## #17: Auslastung kommt aus T3, und T3-Sitzungen laufen wieder in T3 weiter

Der Switcher fragte die Auslastung nur selbst bei Anthropic ab. Wurde er dabei gedrosselt oder verworfen, standen Limit-Pause und Prognose stundenlang ohne Zahlen da, ohne dass es jemand merkte. Accounts, die auch T3 kennt, werden jetzt mit den Zahlen aus T3 geführt; nur für alle anderen fragt der Switcher selbst. Kommt 30 Minuten lang von keiner Seite etwas, steht das in `claude-account limit-compact`, im Webpanel und einmal im Journal.

Außerdem erkennt der Switcher Sitzungen aus T3 Code wieder. Nach einer Limit-Pause setzt er sie jetzt im richtigen T3-Thread fort, statt sie unsichtbar im Hintergrund ein zweites Mal zu starten. Damit läuft auch das Kompaktieren nach einem Subagent wieder. Aufträge, deren Sitzung es nicht mehr gibt, werden abgeschaltet statt in jedem Fenster neu versucht, und eine Fortsetzung funktioniert auch nach einem Account-Wechsel.

## #16: Am Limit wartende Threads laufen weiter, sobald irgendein Account frei wird

Waren alle Accounts gleichzeitig leer, gab der Failover einen Thread nach 30 Minuten still auf. Wurde danach ein Account wieder frei, blieb der Thread trotzdem bis zum Reset seines eigenen Accounts stehen, im schlimmsten Fall Tage. Eigenständige Threads werden jetzt bis zu ihrem eigenen Reset weiter beobachtet, und ein Account, dessen Limit zurückgesetzt wurde, kommt sofort wieder in Frage, auch wenn der Thread dort schon einmal gescheitert ist. Auch Threads, bei denen nach dem Limit noch ein Hintergrundbefehl endete, werden erkannt. Wer wartet, steht mit Grund im Journal und in `claude-account limit-compact`.

Außerdem wird die Auslastung von Pro-, Max-, Team- und Enterprise-Abos wieder gelesen, wenn die Schnittstelle kein Fünf-Stunden-Fenster mehr meldet. Bisher galt das als Messfehler, wodurch Limit-Pause, Prognose und Aufgaben ohne Zahlen dastanden.

## #15: Niedrige Schwellen setzen die Einstellungen nicht mehr zurück

Wer die Schwelle auf 10 % oder weniger gestellt hatte, ohne eine eigene Reserve zu nennen, bekam stillschweigend die Standardeinstellungen: Auto-Wechsel und Fenster-Ping aus, Schwelle 98 %. Dasselbe passierte bei einer Limit-Pause unter 80 %. Beides gilt jetzt so, wie es eingestellt ist. Lässt sich die Einstellungsdatei nicht lesen, wird sie außerdem nicht mehr mit Standardwerten überschrieben, sondern die Änderung mit einer Meldung abgelehnt.

## #14: Am Limit gescheiterte T3-Threads laufen auf einem anderen Account weiter

Sind in T3 mehrere Claude-Instanzen mit eigenem Login eingerichtet, parkt T3 einen Thread, dessen Account mitten in der Aufgabe ans Limit kommt, bis zum Reset. Mit `claude-account limit-compact --failover on` setzt der Hintergrunddienst ihn stattdessen sofort auf der Instanz mit dem freiesten anderen Login fort — derselbe Wechsel wie im Modellwähler von T3, nur automatisch. Instanzen mit gleichem Login werden nie gegeneinander getauscht, ein Schub von Threads leert nicht ein Konto auf einmal, und ein Thread geht nie auf eine Instanz zurück, auf der er schon gescheitert ist, höchstens drei Versuche je Thread in sechs Stunden. Beim Messen zählt auch das Wochenfenster des Thread-Modells, und mit `--scope-session` wirkt der Failover nur auf die gelisteten Sitzungen.

## #13: Ruhende Threads werden nach 30 Minuten kompaktiert

Jeder offene T3-Thread mit Claude-Modell, der eine halbe Stunde nichts getan hat, wird jetzt kompaktiert, solange sein Cache noch warm ist und der Kontext groß genug ist. Erledigte Threads bleiben, wie sie sind, und je Minute sind es höchstens so viele Threads wie bei der Limit-Pause (`max_compactions`). Eingeschaltet wird das mit `claude-account limit-compact --idle-compact-minutes 30`.

## #12: Wartende Threads werden nach einem Subagent kompaktiert

Startet ein T3-Thread einen Subagent im Hintergrund, wartet er oft lange mit vollem Kontext. Ab jetzt kompaktiert der Hintergrunddienst so einen Thread, sobald er ruht und der Cache noch warm ist, wenn der Kontext groß genug ist. Eingeschaltet wird das mit `claude-account limit-compact --after-subagent on`; Fehler stehen einmal im Protokoll statt jede Minute.

## #11 — Das Fünf-Stunden-Fenster startet von selbst, und Aufträge warten darauf

Das Fenster beginnt nicht mit dem Reset, sondern mit der ersten Anfrage danach. Wer nachts um vier nicht am Rechner sitzt, verschiebt damit seine ganzen fünf Stunden — und musste sich bisher selbst einen Wecker stellen, um irgendetwas zu tippen.

Ab jetzt kann der Hintergrunddienst das übernehmen. Sobald die Auslastung kein laufendes Fenster mehr meldet, schickt er von selbst eine kurze Nachricht los und eröffnet es damit zum frühestmöglichen Zeitpunkt; danach steht im Protokoll, bis wann das neue Fenster läuft — meldet die Schnittstelle weiterhin keines, wird das als Fehlschlag gemeldet statt stillschweigend übergangen.

Zusätzlich lassen sich Aufträge hinterlegen, die genau dann anlaufen: ein Prompt mit Arbeitsverzeichnis, einmalig oder in jedem neuen Fenster. Auch eine frühere Sitzung lässt sich auswählen — sie wird dann im Hintergrund fortgesetzt, sobald wieder Kontingent da ist. Ein Auftrag, der bei laufendem Fenster angelegt wird, nimmt niemandem das gerade genutzte Kontingent weg, sondern wartet auf das nächste. Läuft er, steht der Grund im Protokoll; wartet er, ebenfalls. Ein gescheiterter Lauf verbraucht den Auftrag nicht, sondern behält ihn mit der Begründung.

Beides wird im Menü unter „Automatik und Aufgaben" ein- und ausgeschaltet und wirkt sofort, ohne den Dienst neu zu starten. Das Menü kennt außerdem endlich die Auslastungsübersicht und die eigenen Grenzen pro Account, die es bisher nur auf der Kommandozeile gab.

## #10 — Der automatische Wechsel wird jetzt eingeschaltet, statt vorausgesetzt

Ein Wechsel zieht jede laufende Sitzung mit. So etwas gehört nicht standardmäßig an — auch wenn es meistens das Richtige tut.

Der Hintergrunddienst wechselt ab jetzt nur noch, wenn es ausdrücklich eingeschaltet ist. Ohne diesen Schalter fragt er die Auslastung gar nicht erst ab; von Hand bleiben Übersicht und Wechsel unverändert nutzbar. Beim Start steht im Protokoll, welcher der beiden Zustände gerade gilt.

## #9 — Jeder Account kann seine eigene Grenze bekommen

Bisher galt für alle Accounts dieselbe Schwelle. Wer einem Account einen Teil seines Kontingents freihalten wollte — etwa das Wochenlimit für etwas Bestimmtes — konnte das nicht ausdrücken.

Ab jetzt lässt sich pro Account festlegen, ab wie viel Prozent er verlassen wird, getrennt für das Fünf-Stunden- und das Wochenfenster. Eine gesetzte Grenze schützt den Account auch davor, als Ziel gewählt zu werden — sonst wäre die Reserve wertlos. Ist am Ende kein Account mehr unter seiner Grenze, wird eine Reserve angebrochen, statt die Arbeit stehenzulassen; im Protokoll steht dann genau das. Wer das nicht will, macht die Grenze hart: dann wird lieber gewartet.

Gesetzt wird sie mit `claude-account limit <name> --five-hour 80 --seven-day 50`, entfernt mit `--clear`. Erneutes Speichern eines Accounts lässt die Grenzen unangetastet.

Außerdem fragt die Prüfung jetzt sparsamer: solange der aktive Account unter seiner Grenze liegt, werden die anderen gar nicht erst abgerufen. Zahlen werden gemerkt und tragen bis zu einer halben Stunde weiter, falls die Abfrage einmal blockiert — mit Altersangabe in jeder Zeile, die darauf beruht.

## #8 — Wechselt von selbst, bevor das Limit zuschlägt

Bisher merkte man erst mitten in der Arbeit, dass das Fünf-Stunden-Kontingent aufgebraucht war — und musste dann von Hand suchen, welcher der gespeicherten Accounts überhaupt noch Luft hat.

Der Hintergrunddienst liest jetzt einmal pro Minute die Auslastung aller gespeicherten Accounts und wechselt ab 98 Prozent selbstständig auf den mit den meisten freien Kontingenten. Ist gerade keiner frei, wird der genommen, dessen Limit am frühesten wieder zurückgesetzt wird; das Wochenlimit zählt dabei genauso wie das Fünf-Stunden-Fenster. Jede Entscheidung steht mit ihren Zahlen im Protokoll, auch die gegen einen Wechsel.

Die Auslastung lässt sich mit `claude-account usage` jederzeit ansehen, die Entscheidung mit `claude-account auto --dry-run` durchspielen. Abschalten: `watch --no-auto-switch`.

## #7 — Fehlgeschlagene Prüfungen sagen jetzt, woran es lag

Scheiterte die Prüfung eines gespeicherten Zugangs, stand in der Meldung nur „Claude endete mit exit status: 1". Ein erschöpftes Kontingent, ein toter Zugang und eine gestörte Verbindung sahen damit identisch aus — und keiner davon war behebbar, ohne zu raten.

Die Meldung enthält ab jetzt Claudes eigene Begründung. Sieht ein Teil davon wie ein Zugangsschlüssel aus, wird er vorher entfernt, damit nichts Vertrauliches im Protokoll landet.

## #6 — Ein Wechsel reißt keine laufende Sitzung mehr ab

Offene Claude-Sitzungen und IDE-Integrationen übernehmen den Account beim nächsten Befehl von selbst — auch mitten in der Arbeit. Genau deshalb traf ein Wechsel auf einen verbrauchten Zugang alle auf einmal: überall stand plötzlich „401 OAuth access token has expired".

Muss ein gespeicherter Zugang vor dem Wechsel erst verlängert werden, wird er jetzt vorher abseits ausprobiert. Trägt er, wird der dabei erneuerte Stand aktiv; trägt er nicht, bricht der Wechsel ab und der bisherige Account läuft unbeschadet weiter. Ein Zugang, der ohnehin noch gilt, wechselt unverändert sofort.

Die Übersicht behauptet außerdem keine Gültigkeit mehr, die es nicht gibt: ein Account, dessen Verlängerung nachweislich scheiterte, wird als „braucht einen neuen Login" geführt.

## #5 — Ungenutzte Accounts bleiben nutzbar

Ein gespeicherter Zugang verfällt rund 30 Tage nachdem er zuletzt benutzt wurde. Ein Account, den man einen Monat lang liegen ließ, war danach nur noch über einen neuen Anmeldevorgang zu retten — auch wenn sein gespeicherter Stand tagesaktuell war.

Der Hintergrunddienst benutzt jetzt jeden Account, der länger als eine Woche nicht dran war, einmal ganz kurz und verlängert ihn dabei. Der gerade angemeldete Account bleibt davon unberührt. Ist ein Zugang bereits verfallen, wird er nicht angefasst, sondern gemeldet.

## #4 — Gespeicherte Accounts laufen nicht mehr ab

Claude Code tauscht den gespeicherten Zugang bei jeder Verlängerung gegen einen neuen aus. Der Switcher hat den Stand eines Accounts aber nur beim Speichern und beim Wechseln gesichert — dazwischen wurde der abgelegte Stand wertlos, und ein späterer Wechsel zurück endete in „Login expired".

Ein Hintergrunddienst sichert Verlängerungen jetzt laufend in das Profil, zu dem sie gehören. Bleibt unklar, welchem Account ein Stand gehört, wird nichts geschrieben und der Grund protokolliert. Die Übersicht zeigt zusätzlich, wann ein Account zuletzt gesichert wurde und wann sein Zugang abläuft, und warnt eine Woche vorher.

## #3 — Wechsel meldet nicht mehr „Login expired"

Nach einem Wechsel blieb der alte Account eingeloggt und Claude Code verlangte einen neuen Login. Grund: Zum Login gehören zwei Dateien, und nur die Token-Datei wurde getauscht — die zwischengespeicherten Kontodaten zeigten weiter auf den alten Account. Dadurch wanderten außerdem die Tokens des neuen Accounts in das Profil des alten.

Der Wechsel setzt die Kontodaten jetzt zurück, sodass Claude sie passend zum neuen Login neu lädt. Alle übrigen Claude-Einstellungen bleiben unangetastet, und die gespeicherten Profile vermischen sich nicht mehr.

Wichtig: Vor dem Wechsel alle offenen Claude-Code-Sessions beenden. Eine laufende Session schreibt ihren Stand beim Beenden zurück und kann den Wechsel sonst wieder überschreiben.

## #2 — Per Doppelklick bedienen

Der Account-Wechsel erforderte bisher Terminalbefehle und war dadurch unnötig umständlich. Ein Desktop-Starter öffnet nun ein dauerhaftes Terminalmenü zum Speichern, Anmelden, Wechseln und Prüfen der Accounts. Fehler bleiben im Fenster sichtbar und führen zurück ins Menü, statt den Starter zu schließen.

## #1 — Accounts ohne erneuten Browser-Login wechseln

Claude Code konnte lokal nur einen autorisierten Account gleichzeitig halten, wodurch jeder Wechsel erneut durch den Browser-Login fuehrte. Der Switcher speichert jeden einmal autorisierten Account lokal und ersetzt den aktiven Login atomar. Vor dem Wechsel wird der aktuelle Token-Stand zurueckgesichert; unbekannte Logins, ungueltige Profile und fehlgeschlagene Anmeldungen werden nicht ueberschrieben.

Die automatische Pruefung deckt Formatierung, Compiler-Warnungen und alle Wechsel-/Rollback-Tests auf der aktuellen GitHub-Runtime ab.
