# DAW to Discord

Een desktop-app (Tauri 2 + Rust) die het geluid van je DAW live en in stereo in een
Discord-voicekanaal zet, via je eigen bot.

Waarom een bot en niet gewoon je microfoon? Discord haalt je microfoon door
ruisonderdrukking, echo-onderdrukking en automatische volumeregeling. Voor spraak is
dat handig, maar muziek gaat er kapot van. Een bot stuurt het signaal ongefilterd en
in stereo door, met de bitrate die het kanaal toestaat.

```
DAW ──► virtuele kabel / loopback ──► DAW to Discord ──► je bot ──► voicekanaal
```

## Hoe het werkt

- **Audio:** [cpal](https://github.com/RustAudio/cpal) neemt een ingang op. Op Windows
  kun je ook direct een uitgang opnemen (WASAPI-loopback, "wat je hoort").
- **Discord:** [serenity](https://github.com/serenity-rs/serenity) en
  [songbird](https://github.com/serenity-rs/songbird) verzorgen de bot en de voice-
  verbinding, inclusief de end-to-end-encryptie (DAVE) die Discord voor voice verplicht.
- **Jitterbuffer:** de geluidskaart en Discord lopen elk op hun eigen klok. Een kleine
  buffer (standaard 60 ms) vangt dat op. Bij een tekort stuurt de app even stilte, bij
  een overschot gooit hij het oudste stuk weg, zodat de vertraging niet blijft oplopen.
  Andere samplerates dan 48 kHz worden automatisch omgezet.

## 1. Een Discord-bot maken (eenmalig)

1. Ga naar het [Discord Developer Portal](https://discord.com/developers/applications)
   en klik op **New Application**. Geef hem een naam, bijvoorbeeld "DAW".
2. Open links **Bot** en klik op **Reset Token**. Kopieer het token.
   Deel het met niemand: met het token kan iedereen je bot besturen.
3. Je hebt geen "Privileged Gateway Intents" nodig.
4. Start de app, plak het token en klik op **Verbinden**.
5. Klik op **Nodig hem uit** en kies je server. De bot vraagt alleen de rechten
   *Kanaal bekijken*, *Verbinden* en *Spreken*.

## 2. Je DAW-audio naar de app sturen

### Windows

Je kunt kiezen uit twee opties:

- **Systeemaudio (het makkelijkst):** kies in de app onder *Systeemaudio (wat je hoort)*
  de uitgang waar je DAW op speelt. Alles wat via die uitgang klinkt gaat dan naar
  Discord, dus ook meldingsgeluiden van Windows.
- **Virtuele kabel (alleen de DAW):** installeer [VB-Cable](https://vb-audio.com/Cable/),
  zet de uitgang van je DAW op **CABLE Input** en kies in de app **CABLE Output**.
  Wil je jezelf ook horen? Ga in Windows naar *Geluid → Opnemen → CABLE Output →
  Eigenschappen → Luisteren* en vink *Luisteren naar dit apparaat* aan.

Gebruikt je DAW een **ASIO**-driver? Dan kan Windows de audio vaak niet tegelijk
gebruiken. Mogelijke oplossingen:

- de loopback-functie van je audio-interface (veel Focusrite-, MOTU- en RME-interfaces
  hebben die); kies in de app de interface en het juiste kanaalpaar, bijvoorbeeld 3 + 4;
- [VoiceMeeter](https://vb-audio.com/Voicemeeter/), dat ASIO en Windows-audio
  aan elkaar koppelt;
- in je DAW de WASAPI-driver kiezen in plaats van ASIO.

### macOS

1. Installeer [BlackHole 2ch](https://existential.audio/blackhole/).
2. Wil je ook zelf meeluisteren? Maak in **Audio-MIDI-configuratie** een
   *Apparaat met meerdere uitgangen* met je koptelefoon of speakers én BlackHole.
3. Zet de uitgang van je DAW op dat apparaat (of direct op BlackHole).
4. Kies in de app **BlackHole 2ch**. De eerste keer vraagt macOS of de app de
   microfoon mag gebruiken: sta dat toe, want zo heet audio-opname op macOS.

### Linux

Met PipeWire of PulseAudio kies je in de app de *monitor* van je uitgang. Je kunt ook
met `pavucontrol` de opname van de app naar de gewenste monitor zetten.

## 3. Streamen

1. Kies in de app een **server** en een **voicekanaal**.
2. Klik op **Start streamen**. De bot komt het kanaal binnen en speelt je DAW af.
3. Met de niveaumeter zie je of er signaal binnenkomt. Blijft hij leeg, dan klopt de
   routing uit stap 2 nog niet.

Tips voor de beste kwaliteit:

- Zet de **bitrate van het voicekanaal** in Discord omhoog. Zonder Server Boost kan
  dat tot 96 kbps, met boosts tot 384 kbps. De app gebruikt nooit meer dan het kanaal
  toestaat en meldt het als het kanaal lager staat dan jouw instelling.
- Hoor je haperingen? Zet de **buffer** op 100 of 200 ms. Dat geeft iets meer
  vertraging maar is stabieler. Het aantal haperingen staat onderaan in de app.
- Laat je master niet clippen. Discord kan niet harder dan 0 dBFS.

Je instellingen, inclusief het bot-token, worden lokaal opgeslagen in de
configuratiemap van de app (`settings.json`):

- Windows: `%APPDATA%\com.dawtodiscord.app\`
- macOS: `~/Library/Application Support/com.dawtodiscord.app/`
- Linux: `~/.config/com.dawtodiscord.app/`

## Zelf bouwen

Benodigd:

- [Rust](https://rustup.rs/) (stable)
- [Node.js](https://nodejs.org/) 18 of nieuwer (alleen voor de Tauri-CLI)
- [CMake](https://cmake.org/download/), omdat libopus statisch wordt meegebouwd
- De [Tauri-voorwaarden](https://v2.tauri.app/start/prerequisites/) voor je OS.
  Op Windows: de *Microsoft C++ Build Tools* en WebView2 (zit al in Windows 11).
  Op Linux heb je daarnaast `libasound2-dev` nodig.

```bash
npm install
```

```bash
npm run dev
```

```bash
npm run build
```

`npm run dev` start de app in ontwikkelmodus. `npm run build` maakt een installer in
`src-tauri/target/release/bundle/`.

Je kunt de installers ook door GitHub laten bouwen: open het tabblad **Actions**, kies
**Build** en klik op **Run workflow**. Je vindt de bestanden voor Windows, macOS en
Linux daarna onder *Artifacts*. De builds zijn niet ondertekend, dus Windows SmartScreen
en macOS Gatekeeper geven de eerste keer een waarschuwing.

Tests:

```bash
cd src-tauri && cargo test
```

## Projectindeling

```
src/                 frontend (HTML/CSS/JS, geen bundler nodig)
src-tauri/src/
  audio.rs           apparaten, opname, jitterbuffer en live-bron voor songbird
  discord.rs         bot, servers/kanalen, voice-verbinding
  lib.rs             Tauri-commando's, instellingen, niveaumeter
```
